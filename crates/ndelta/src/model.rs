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

    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        self.probs[1..].iter_mut().for_each(f);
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
        decode_tree(dec, &mut self.probs, Self::BITS) - SIZE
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

/// Decodes `levels` bits down the binary tree `probs` (children of node `n` at `2n` and
/// `2n + 1`), loading both children's probabilities before the bit that chooses between
/// them is known. Returns the node reached.
#[inline]
fn decode_tree(dec: &mut Decoder<'_>, probs: &mut [Prob], levels: u32) -> usize {
    let mut node = 1;
    let mut prob = probs[1];
    for _ in 0..levels {
        let children = probs
            .get(2 * node..2 * node + 2)
            .map_or([0, 0], |c| [c[0], c[1]]);
        let (bit, updated) = dec.bit_of(prob);
        probs[node] = updated;
        node = (node << 1) | usize::from(bit);
        prob = children[usize::from(bit)];
    }
    node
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
    let slot = n.ilog2();
    (slot as usize, slot, n ^ (1 << slot))
}

impl NumCoder {
    pub(crate) fn new() -> Self {
        Self {
            slot: BitTree::new(),
            mantissa: std::array::from_fn(|_| BitTree::new()),
        }
    }

    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        self.slot.visit(f);
        for tree in &mut self.mantissa {
            tree.visit(f);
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
        let node = decode_tree(dec, &mut self.mantissa[slot].probs, modeled);
        let top = (node ^ (1 << modeled)) as u64;
        let n = (1u64 << bits) | (top << raw) | dec.direct(raw);
        n - 1
    }

    /// [`NumCoder::price`] from prices of its parts cached in `cache` for epoch `epoch`.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn cached_price(&self, value: u64, cache: &NumPrices, epoch: u32) -> u32 {
        let (slot, bits, mantissa) = split(value);
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let top = (mantissa >> raw) as usize;
        let slot_cell = &cache.slot[slot];
        let slot_price = match slot_cell.get() {
            (price, e) if e == epoch => price,
            _ => {
                let fresh = self.slot.price(slot);
                slot_cell.set((fresh, epoch));
                fresh
            }
        };
        let top_cell = &cache.top[slot][top];
        let top_price = match top_cell.get() {
            (price, e) if e == epoch => price,
            _ => {
                let tree = &self.mantissa[slot];
                let mut node = 1;
                let mut fresh = 0;
                for i in (0..modeled).rev() {
                    let bit = (top >> i) & 1;
                    fresh += price(tree.probs[node], bit != 0);
                    node = (node << 1) | bit;
                }
                top_cell.set((fresh, epoch));
                fresh
            }
        };
        slot_price + top_price + (raw << PRICE_FRAC)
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

/// Prices of a [`NumCoder`]'s bit lengths and modeled mantissa bits, each with the epoch it
/// was computed in.
#[derive(Debug)]
pub(crate) struct NumPrices {
    slot: [std::cell::Cell<(u32, u32)>; SLOTS],
    top: [[std::cell::Cell<(u32, u32)>; 1 << MODELED_BITS]; SLOTS],
}

impl NumPrices {
    pub(crate) fn new() -> Self {
        let stale = || std::cell::Cell::new((0, u32::MAX));
        Self {
            slot: std::array::from_fn(|_| stale()),
            top: std::array::from_fn(|_| std::array::from_fn(|_| stale())),
        }
    }
}

const LIT_TABLE: usize = 0x300;
/// Bytes of the base sampled for byte-pair statistics.
const O1_SAMPLE: usize = 1 << 10;
/// Context tables reserved up front: all there can be. Growing the tables instead moved them
/// between allocations of increasing size, and those above the allocator's mapping
/// threshold were page-faulted in afresh for each delta (small deltas decoded 1.6x slower).
/// Only the pages of tables in use are ever touched.
const RESERVED_CONTEXTS: usize = 256;
/// Update count seeded probabilities start with.
const SEED_COUNT: u16 = 4;
/// How many pseudo-observations the overall byte frequencies add to a context's own.
const SEED_STRENGTH: u64 = 128;
/// The trained prior counts as 256 observations: its frequencies sum to 4096. A base whose
/// sampled byte pairs are less than `COMMON_PERCENT` percent common in the prior gets 64.
const PRIOR_SHIFT: u32 = O0_SCALE - 12 + 8;
const COMMON_PERCENT: usize = 92;
/// Byte pairs of the base sample that test it.
const FIT_SAMPLE: usize = 256;
/// Fixed-point scale of the overall byte frequencies.
const O0_SCALE: u32 = 20;

/// Order-1 literal model with an optional "match byte" that steers the first bits.
///
/// A context starts from what followed its byte in the base, blended with the base's overall
/// byte frequencies and with what followed it in the literals of real deltas: a delta codes
/// too few literals to learn much, and the base sample is small. Tables are allocated on first
/// use and each node is seeded the first time it is visited, from cumulative weights that are
/// mostly shared or static, so a context that codes a couple of literals costs a couple of
/// divisions.
#[derive(Clone, Debug)]
pub(crate) struct LitCoder {
    slot: Vec<u16>,
    probs: Vec<Prob>,
    /// The context of each allocated table.
    contexts: Vec<u16>,
    /// Cumulative overall byte weights of the base.
    o0: [u64; 257],
    o1_next: Vec<u8>,
    o1_start: [u16; 257],
    /// Per byte value, one plus the index of its cumulative follower counts in `own`.
    own_slot: [u16; 256],
    own: Vec<[u16; 257]>,
    prior_shift: u32,
    seeded: bool,
}

/// The cumulative seed weights of one context.
struct Weights<'a> {
    own: &'a [u16; 257],
    o0: &'a [u64; 257],
    prior: &'static [u8; 514],
    prior_shift: u32,
}

impl Weights<'_> {
    /// The weight of byte values below `x`.
    #[inline]
    fn at(&self, x: usize) -> u64 {
        let prior = u64::from(crate::lit_prior::below(self.prior, x));
        (u64::from(self.own[x]) << O0_SCALE) + self.o0[x] + (prior << self.prior_shift)
    }
}

impl LitCoder {
    pub(crate) fn new() -> Self {
        Self {
            slot: vec![0; 256],
            probs: Vec::new(),
            contexts: Vec::new(),
            o0: [0; 257],
            o1_next: Vec::new(),
            o1_start: [0; 257],
            own_slot: [0; 256],
            own: Vec::new(),
            prior_shift: PRIOR_SHIFT,
            seeded: false,
        }
    }

    pub(crate) fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Learns byte statistics from `chunks` of the base to start new contexts from. Byte
    /// frequencies use all of them, byte pairs only the first `O1_SAMPLE` bytes.
    pub(crate) fn seed_from<'a>(&mut self, chunks: impl Iterator<Item = &'a [u8]> + Clone) {
        let mut lanes = [[0u32; 256]; 4];
        for chunk in chunks.clone() {
            let (quads, rest) = chunk.as_chunks::<4>();
            for q in quads {
                lanes[0][usize::from(q[0])] += 1;
                lanes[1][usize::from(q[1])] += 1;
                lanes[2][usize::from(q[2])] += 1;
                lanes[3][usize::from(q[3])] += 1;
            }
            for &b in rest {
                lanes[0][usize::from(b)] += 1;
            }
        }
        let o0: [u64; 256] = std::array::from_fn(|b| {
            u64::from(lanes[0][b] + lanes[1][b] + lanes[2][b] + lanes[3][b])
        });
        let mut pair_chunks: Vec<&[u8]> = Vec::with_capacity(4);
        let mut budget = O1_SAMPLE;
        for c in chunks {
            if budget == 0 {
                break;
            }
            let take = c.len().min(budget + 1);
            budget = budget.saturating_sub(take.saturating_sub(1));
            pair_chunks.push(&c[..take]);
        }
        let mut start = [0u16; 257];
        for chunk in &pair_chunks {
            for &prev in &chunk[..chunk.len().saturating_sub(1)] {
                start[usize::from(prev) + 1] += 1;
            }
        }
        for i in 1..257 {
            start[i] += start[i - 1];
        }
        let mut fill = start;
        let mut next = vec![0u8; usize::from(start[256])];
        for chunk in &pair_chunks {
            for pair in chunk.windows(2) {
                let slot = &mut fill[usize::from(pair[0])];
                next[usize::from(*slot)] = pair[1];
                *slot += 1;
            }
        }
        let total: u64 = o0.iter().sum();
        let scale = (1u64 << (O0_SCALE + 32)) / (2 * total + 256);
        let mut sum = 0;
        for (cumulative, &count) in self.o0[1..].iter_mut().zip(&o0) {
            sum += SEED_STRENGTH * (((count * 2 + 1) * scale) >> 32);
            *cumulative = sum;
        }
        self.prior_shift = PRIOR_SHIFT;
        // A base unlike the training data (base64, binary) gets less of the prior.
        let mut pairs = 0;
        let mut common = 0;
        for chunk in &pair_chunks {
            let chunk = &chunk[..chunk.len().min(FIT_SAMPLE + 1 - pairs.min(FIT_SAMPLE))];
            for w in chunk.windows(2) {
                common += usize::from(crate::lit_prior::common(w[0], w[1]));
            }
            pairs += chunk.len().saturating_sub(1);
        }
        self.prior_shift = if common * 100 < pairs * COMMON_PERCENT {
            PRIOR_SHIFT - 2
        } else {
            PRIOR_SHIFT
        };
        self.o1_next = next;
        self.o1_start = start;
        self.seeded = true;
        self.probs.reserve(LIT_TABLE * RESERVED_CONTEXTS);
        self.contexts.reserve(RESERVED_CONTEXTS);
        self.own.reserve(RESERVED_CONTEXTS);
    }

    /// Cumulative counts of what followed byte `c` in the base sample.
    fn own_counts(followers: &[u8], own: &mut [u16; 257]) {
        const Q: usize = 64;
        for &b in followers {
            own[usize::from(b) + 1] += 1;
        }
        // Running sums in four independent quarters, then each quarter offset by the ones
        // before it: four short dependency chains instead of one long one.
        for i in 2..=Q {
            for q in 0..4 {
                own[q * Q + i] += own[q * Q + i - 1];
            }
        }
        for q in 1..4 {
            let before = own[q * Q];
            for x in &mut own[q * Q + 1..=q * Q + Q] {
                *x += before;
            }
        }
    }

    /// Index in `own` of the follower counts of the byte in context `ctx`, computing them on
    /// first use.
    #[allow(clippy::cast_possible_truncation)]
    fn own_index(&mut self, ctx: u16) -> usize {
        let c = usize::from(ctx & 0xff);
        if self.own_slot[c] == 0 {
            let followers = self
                .o1_next
                .get(usize::from(self.o1_start[c])..usize::from(self.o1_start[c + 1]))
                .unwrap_or_default();
            self.own.push([0; 257]);
            if let Some(own) = self.own.last_mut() {
                Self::own_counts(followers, own);
            }
            self.own_slot[c] = self.own.len() as u16;
        }
        usize::from(self.own_slot[c]) - 1
    }

    fn weights<'a>(&'a self, ctx: u16, own: &'a [u16; 257]) -> Weights<'a> {
        Weights {
            own,
            o0: &self.o0,
            prior: crate::lit_prior::row(usize::from(ctx)),
            prior_shift: self.prior_shift,
        }
    }

    /// Seed probability of tree node `node` (1..256) under cumulative weights `sums`.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    fn node_seed(sums: &Weights<'_>, node: usize) -> Prob {
        let depth = usize::BITS - 1 - node.leading_zeros();
        let span = 256 >> depth;
        let lo = (node - (1 << depth)) * span;
        let first = sums.at(lo);
        // The weights stay far below 2^63: through `i64`, the conversion is one instruction.
        let zero = (sums.at(lo + span / 2) - first).cast_signed() as f32;
        let all = (sums.at(lo + span) - first).max(1).cast_signed() as f32;
        let one = (1u32 << crate::rc::PROB_BITS) as f32;
        let p = (zero / all * one).clamp(48.0, one - 48.0);
        crate::rc::make_prob(p as u16, SEED_COUNT)
    }

    /// Seed of cell `index`. A matched-literal node starts like the plain node it shadows,
    /// except at the last bit of a byte that has matched so far: the literal almost never
    /// equals the match byte, which would have extended the copy.
    fn seed(sums: &Weights<'_>, index: usize) -> Prob {
        let node = index & 0xff;
        if index < 0x100 || node < 0x80 {
            return Self::node_seed(sums, node);
        }
        let match_bit = (index - 0x100) >> 8;
        let agree = 1 << (crate::rc::PROB_BITS - 6);
        let zero = if match_bit == 0 {
            agree
        } else {
            (1 << crate::rc::PROB_BITS) - agree
        };
        crate::rc::make_prob(zero, SEED_COUNT)
    }

    pub(crate) fn prepare(&mut self, before: u8) {
        self.table_index(before);
    }

    /// Start of the table for `ctx`, allocating it on first use.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn table_index(&mut self, before: u8) -> usize {
        let ctx = u16::from(before);
        let slot = usize::from(self.slot[usize::from(ctx)]);
        if slot != 0 {
            return slot - 1;
        }
        self.own_index(ctx);
        self.contexts.push(ctx);
        self.probs.resize(self.probs.len() + LIT_TABLE, 0);
        self.slot[usize::from(ctx)] = self.contexts.len() as u16;
        self.contexts.len() - 1
    }

    /// The probability at `index` of table `t`, seeding it on first visit.
    #[inline(always)]
    fn prob(&mut self, t: usize, index: usize) -> &mut Prob {
        let cell = t * LIT_TABLE + index;
        if self.probs[cell] == 0 {
            self.probs[cell] = self.first_seed(t, index);
        }
        &mut self.probs[cell]
    }

    #[cold]
    #[inline(never)]
    fn first_seed(&self, t: usize, index: usize) -> Prob {
        let ctx = self.contexts[t];
        let own = &self.own[usize::from(self.own_slot[usize::from(ctx & 0xff)]) - 1];
        Self::seed(&self.weights(ctx, own), index)
    }

    #[inline]
    pub(crate) fn encode(&mut self, enc: &mut Encoder, before: u8, byte: u8, matched: Option<u8>) {
        let t = self.table_index(before);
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
            enc.bit(self.prob(t, index), bit != 0);
            node = (node << 1) | bit;
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>, before: u8, matched: Option<u8>) -> u8 {
        let t = self.table_index(before);
        let ctx = self.contexts[t];
        let sums = Weights {
            own: &self.own[usize::from(self.own_slot[usize::from(ctx & 0xff)]) - 1],
            o0: &self.o0,
            prior: crate::lit_prior::row(usize::from(ctx)),
            prior_shift: self.prior_shift,
        };
        let Some(probs) = self
            .probs
            .get_mut(t * LIT_TABLE..)
            .and_then(<[Prob]>::first_chunk_mut::<LIT_TABLE>)
        else {
            return 0;
        };
        let mut node = 1usize;
        if let Some(m) = matched.map(usize::from) {
            // While the bits agree with the match byte, cells of their own (see `seed`).
            for i in (0..8).rev() {
                let mb = (m >> i) & 1;
                let index = 0x100 + (mb << 8) + node;
                let mut prob = probs[index];
                if prob == 0 {
                    prob = Self::seed(&sums, index);
                }
                let (bit, updated) = dec.bit_of(prob);
                probs[index] = updated;
                node = (node << 1) | usize::from(bit);
                if usize::from(bit) != mb {
                    break;
                }
            }
            if node >= 0x100 {
                return node as u8;
            }
        }
        // The rest of the tree, with both children's probabilities loaded before the bit
        // that chooses between them is known.
        let mut prob = probs[node];
        if prob == 0 {
            prob = Self::node_seed(&sums, node);
        }
        loop {
            let children = [probs[(2 * node) & 0xff], probs[(2 * node + 1) & 0xff]];
            let (bit, updated) = dec.bit_of(prob);
            probs[node] = updated;
            node = (node << 1) | usize::from(bit);
            if node >= 0x100 {
                return node as u8;
            }
            prob = children[usize::from(bit)];
            if prob == 0 {
                prob = Self::node_seed(&sums, node);
            }
        }
    }

    /// Price of coding `byte` after `before`. Seeds the cells it reads, as coding them
    /// would: their seeds do not depend on what was coded before.
    #[inline]
    pub(crate) fn price(&mut self, before: u8, byte: u8, matched: Option<u8>) -> u32 {
        let t = self.table_index(before);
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
            total += price(*self.prob(t, index), bit != 0);
            node = (node << 1) | bit;
        }
        total
    }
}
