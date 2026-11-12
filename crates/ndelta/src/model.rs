//! Probability models shared by the encoder and decoder.

use crate::prelude::*;

use crate::rc::{Decoder, Encoder, PRICE_FRAC, Prob, price};

/// Binary tree over `BITS`-bit symbols.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BitTree<const SIZE: usize> {
    probs: [Prob; SIZE],
}

impl<const SIZE: usize> BitTree<SIZE> {
    const BITS: u32 = SIZE.trailing_zeros();

    pub(crate) const fn new() -> Self {
        Self { probs: [0; SIZE] }
    }

    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut [Prob])) {
        f(&mut self.probs[1..]);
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

/// Decodes `levels` bits (at most `SIZE`'s) down the binary tree `probs` (children of node
/// `n` at `2n` and `2n + 1`), loading both children's probabilities before the bit that
/// chooses between them is known. Returns the node reached. Indexes are masked to the
/// tree's size, which spares the bounds checks: at the last level the loads wrap, unused.
#[inline]
fn decode_tree<const SIZE: usize>(dec: &mut Decoder<'_>, probs: &mut [Prob; SIZE], levels: u32) -> usize {
    let mask = SIZE - 1;
    let mut node = 1;
    let mut prob = probs[1 & mask];
    for _ in 0..levels {
        let children = [probs[(2 * node) & mask], probs[(2 * node + 1) & mask]];
        let (bit, updated) = dec.bit_of(prob);
        probs[node & mask] = updated;
        node = (node << 1) | usize::from(bit);
        prob = children[usize::from(bit)];
    }
    node
}

const SLOTS: usize = 64;
pub(crate) const MODELED_BITS: u32 = 4;

/// Codes an unsigned integer as a modeled bit length followed by its mantissa,
/// whose top `MODELED_BITS` bits are modeled per bit length and the rest sent raw.
#[derive(Clone, Copy, Debug)]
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
            mantissa: core::array::from_fn(|_| BitTree::new()),
        }
    }

    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut [Prob])) {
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

    /// [`NumCoder::encode`] but for the lowest `low` raw bits (fewer if it has fewer), which
    /// the caller codes: returns how many.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn encode_above(&mut self, enc: &mut Encoder, value: u64, low: u32) -> u32 {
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
        let low = raw.min(low);
        enc.direct(mantissa >> low, raw - low);
        low
    }

    /// [`NumCoder::decode`] without the lowest `low` raw bits (fewer if it has fewer): the
    /// value plus one with those bits zero, and how many they are.
    #[inline]
    pub(crate) fn decode_above(&mut self, dec: &mut Decoder<'_>, low: u32) -> (u64, u32) {
        let slot = self.slot.decode(dec);
        #[allow(clippy::cast_possible_truncation)]
        let bits = slot as u32;
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let node = decode_tree(dec, &mut self.mantissa[slot & (SLOTS - 1)].probs, modeled);
        let top = (node ^ (1 << modeled)) as u64;
        let low = raw.min(low);
        ((1u64 << bits) | (top << raw) | (dec.direct(raw - low) << low), low)
    }

    #[inline]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>) -> u64 {
        let slot = self.slot.decode(dec);
        #[allow(clippy::cast_possible_truncation)]
        let bits = slot as u32;
        let modeled = bits.min(MODELED_BITS);
        let raw = bits - modeled;
        let node = decode_tree(dec, &mut self.mantissa[slot & (SLOTS - 1)].probs, modeled);
        let top = (node ^ (1 << modeled)) as u64;
        let n = (1u64 << bits) | (top << raw) | dec.direct(raw);
        n - 1
    }

    /// [`NumCoder::price`] from prices of its parts cached in `cache` for epoch `epoch`.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn cached_price<const S: usize>(&self, value: u64, cache: &NumPrices<S>, epoch: u32) -> u32 {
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
pub(crate) struct NumPrices<const S: usize = SLOTS> {
    slot: [core::cell::Cell<(u32, u32)>; S],
    top: [[core::cell::Cell<(u32, u32)>; 1 << MODELED_BITS]; S],
}

/// A price cache entry that holds no price (only ever copied into new caches).
#[allow(clippy::declare_interior_mutable_const)]
pub(crate) const STALE: core::cell::Cell<(u32, u32)> = core::cell::Cell::new((0, u32::MAX));

impl<const S: usize> NumPrices<S> {
    pub(crate) fn new() -> Self {
        Self { slot: [STALE; S], top: [const { [STALE; 1 << MODELED_BITS] }; S] }
    }
}

const LIT_TABLE: usize = 0x300;
/// Bytes of the base sampled for byte-pair statistics.
const O1_SAMPLE: usize = 1 << 10;
/// The same from the wide sample of coders with order-2 contexts: all of it (the follower
/// counts are `u16`).
const O1_WIDE_SAMPLE: usize = u16::MAX as usize - 1;
/// The wide sample's follower counts weigh a quarter as much against the overall byte
/// frequencies (fair3 tuning at level 5: −0.08% more than at full weight).
const WIDE_OWN_SHIFT: u32 = 2;
/// Context tables reserved up front: all there can be. Growing the tables instead moved them
/// between allocations of increasing size, and those above the allocator's mapping
/// threshold were page-faulted in afresh for each delta (small deltas decoded 1.6x slower).
/// Only the pages of tables in use are ever touched.
const RESERVED_CONTEXTS: usize = 256 * 5;
/// Values of the x86 field slot in a literal context's high byte ([`crate::codec::x86_slot`]).
pub(crate) const X86_SLOTS: usize = 9;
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
    /// For ARM64 code, the same per place in a four-byte instruction: the trees of ARM64
    /// literal contexts start from those of their place.
    lanes: Option<Box<[[u64; 257]; 4]>>,
    o1_next: Vec<u8>,
    o1_start: [u16; 257],
    /// Per byte value, one plus the index of its cumulative follower counts in `own`.
    own_slot: [u16; 256],
    own: Vec<[u16; 257]>,
    /// How far the follower counts in `own` weigh less ([`WIDE_OWN_SHIFT`]).
    own_shift: u32,
    prior_shift: u32,
    seeded: bool,
    /// The second model of binary literals, if this coder mixes one in.
    mix: Option<Box<Mix>>,
    /// A second model an earlier delta used, whose memory a later one reuses
    /// ([`LitCoder::renew`]).
    spare_mix: Option<Box<Mix>>,
}

/// `len` zeros: in `buf`'s memory if it holds as many, else as `vec![0; len]` makes them, in
/// memory the allocator hands out zeroed (fresh pages need no writing, and growing an emptied
/// buffer would copy what it held).
fn zeroed<T: Copy + Default>(mut buf: Vec<T>, len: usize) -> Vec<T> {
    if buf.capacity() < len {
        return vec![T::default(); len];
    }
    buf.clear();
    buf.resize(len, T::default());
    buf
}

/// Table slots of a [`LitCoder`].
const LIT_SLOTS: usize = 256 * if X86_SLOTS > 5 { X86_SLOTS } else { 5 };

/// Classes of the byte before for [`Mix`]: zero, `FF`, below `10`, other ASCII, other high.
const MIX_CLASSES: usize = 5;

/// [`MIX_CLASSES`] of each byte value.
const MIX_CLASS: [u8; 256] = {
    let mut classes = [4; 256];
    let mut b = 0;
    while b < 256 {
        classes[b] = match b {
            0 => 0,
            0xff => 1,
            1..=0x0f => 2,
            0x10..=0x7f => 3,
            _ => 4,
        };
        b += 1;
    }
    classes
};

/// Quantization of each probability for the [`Mix`] table: `PROB_BITS - MIX_SHIFT` bits.
const MIX_SHIFT: u32 = crate::rc::PROB_BITS - 4;
/// Cells of the [`Mix`] table: matched or not, by both quantized probabilities.
const MIX_CELLS: usize = 2 << (2 * (crate::rc::PROB_BITS - MIX_SHIFT));
/// Adaptation rate of the [`Mix`] table, as a shift.
const MIX_RATE: u32 = 6;

/// Groups of the order-2 sample from this many pairs are sorted in four lanes: a lane costs
/// about 1K instructions to set up, and saves up to a few cycles per pair where pairs repeat.
const LANES_FROM: usize = 1 << 10;

/// Log2 of the hash buckets of the order-2 sample index (of whole bases, or with the
/// context-mixing model).
const O2_BUCKET_BITS: u32 = 12;

/// Log2 of the hash buckets of the order-3 sample index.
const O3_BUCKET_BITS: u32 = 14;

/// Chunks of 1 KiB spread over the base whose byte pairs seed order-2 nodes (fair3 tuning at
/// level 5: 32 chunks +0.07%, 128 −0.15%, 1024 −0.24%, each decode building a larger index).
pub(crate) const O2_SAMPLE_CHUNKS: usize = 64;

/// Weight of the order-1 probability against the sample's counts in an order-2 seed (in
/// observations; 4 was 0.1% larger, 2 0.05%).
const O2_SEED_WEIGHT: u32 = 1;

/// Most updates an order-2 seed counts as.
const O2_SEED_COUNT: u32 = 2;

/// The tables of a [`Mix`] by context, numbered in the order of their first visit, as a
/// directory of all contexts would number them (so the tables, their order and every
/// probability are the same), in the smaller of two forms. A direct directory of 2^16
/// order-2 contexts is 256 KiB touched in key order, of which a delta visits hundreds; an
/// open-addressed hash table (linear probing, at most half full: expected probes 1.5 for a
/// hit, 2.5 for a miss) of `(context + 1, number)` takes 16 to 32 bytes per visited context,
/// from one page. It is kept while it is smaller than the directory: a growth that would
/// make it as large moves its numbers into the directory instead, so neither form ever
/// takes more than the directory (the binary model's 1,280 contexts: 5 KiB) would.
#[derive(Clone, Debug)]
struct Tables {
    /// The hash table's cells, `(0, _)` empty; none once direct.
    cells: Vec<(u32, u32)>,
    /// The directory, one plus each context's number (0: not visited), once direct.
    direct: Vec<u32>,
    contexts: usize,
    len: u32,
}

impl Tables {
    /// Cells of a new hash table: one page's worth, the least the first visit touches anyway.
    const FIRST: usize = 4096 / size_of::<(u32, u32)>();

    /// Empty, for `contexts` contexts, in the memory of `cells` and `direct`.
    fn renew((cells, direct): (Vec<(u32, u32)>, Vec<u32>), contexts: usize) -> Self {
        let mut tables = Self { cells, direct, contexts, len: 0 };
        if Self::FIRST * size_of::<(u32, u32)>() < contexts * size_of::<u32>() {
            tables.cells = zeroed(tables.cells, Self::FIRST);
            tables.direct.clear();
        } else {
            tables.cells.clear();
            tables.direct = zeroed(tables.direct, contexts);
        }
        tables
    }

    /// Both forms' memory, for a new model.
    fn take(&mut self) -> (Vec<(u32, u32)>, Vec<u32>) {
        (core::mem::take(&mut self.cells), core::mem::take(&mut self.direct))
    }

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    fn home(key: u32, mask: usize) -> usize {
        // The top bits of a multiplicative hash: `mask + 1` is a power of two from `FIRST`
        // (2^9) to 2^14 (half the directory's bytes for 2^16 contexts), so the shift is 18
        // to 23.
        let bits = (mask + 1).trailing_zeros();
        (key.wrapping_mul(0x9e37_79b1) >> (32 - bits)) as usize
    }

    /// The number of `ctx`'s table, and whether this is its first visit (it then gets the
    /// next number).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn number(&mut self, ctx: usize) -> (usize, bool) {
        if self.cells.is_empty() {
            let slot = &mut self.direct[ctx];
            if *slot != 0 {
                return (*slot as usize - 1, false);
            }
            self.len += 1;
            *slot = self.len;
            return (self.len as usize - 1, true);
        }
        let key = ctx as u32 + 1;
        let mask = self.cells.len() - 1;
        let mut at = Self::home(key, mask);
        loop {
            let (k, n) = self.cells[at];
            if k == key {
                return (n as usize, false);
            }
            if k == 0 {
                break;
            }
            at = (at + 1) & mask;
        }
        let n = self.len;
        self.len += 1;
        self.cells[at] = (key, n);
        if 2 * self.len as usize > self.cells.len() {
            self.grow();
        }
        (n as usize, true)
    }

    /// Twice the cells, each entry moved to its place there; or, if those would take as
    /// much as the directory, the directory.
    #[cold]
    fn grow(&mut self) {
        let old = core::mem::take(&mut self.cells);
        if 2 * old.len() * size_of::<(u32, u32)>() >= self.contexts * size_of::<u32>() {
            self.direct = zeroed(core::mem::take(&mut self.direct), self.contexts);
            for (k, n) in old.into_iter().filter(|&(k, _)| k != 0) {
                self.direct[k as usize - 1] = n + 1;
            }
            return;
        }
        self.cells = vec![(0, 0); 2 * old.len()];
        let mask = self.cells.len() - 1;
        for (k, n) in old.into_iter().filter(|&(k, _)| k != 0) {
            let mut at = Self::home(k, mask);
            while self.cells[at].0 != 0 {
                at = (at + 1) & mask;
            }
            self.cells[at] = (k, n);
        }
    }
}

/// What followed each order-2 table's byte pair in the base sample, which its nodes start
/// from: the followers sorted, table after table (`ends`: where each table's end). Per
/// table, a list of n followers takes n bytes where the cumulative counts took 514; and
/// summed over tables the lists need no bound of their own: every triple of the sample
/// follows exactly one pair, so all lists together hold at most the sample's triples
/// (`O1_WIDE_SAMPLE`), whichever pairs a delta visits. A node's counts are then three binary
/// searches instead of three reads, once per node and table (its first visit).
#[derive(Clone, Debug, Default)]
struct Seeds {
    followers: Vec<u8>,
    ends: Vec<u32>,
}

impl Seeds {
    /// The followers of table `n`, sorted (`None` without seeds).
    #[inline(always)]
    fn of(&self, n: usize) -> Option<&[u8]> {
        let end = *self.ends.get(n)? as usize;
        let start = n.checked_sub(1).map_or(0, |p| self.ends[p] as usize);
        Some(&self.followers[start..end])
    }

    /// Appends the next table's `followers`, sorted: a counting sort that visits only the byte
    /// values present (a bit each), so linear in the followers and their distinct values.
    #[allow(clippy::cast_possible_truncation)]
    fn push(&mut self, followers: impl Iterator<Item = u8>) {
        let mut counts = [0u16; 256];
        let mut present = [0u64; 4];
        for f in followers {
            counts[usize::from(f)] += 1;
            present[usize::from(f >> 6)] |= 1 << (f & 63);
        }
        for (word, mut bits) in present.into_iter().enumerate() {
            while bits != 0 {
                let b = word << 6 | bits.trailing_zeros() as usize;
                bits &= bits - 1;
                self.followers.extend(core::iter::repeat_n(b as u8, usize::from(counts[b])));
            }
        }
        // At most `O1_WIDE_SAMPLE` bytes in all (above).
        self.ends.push(self.followers.len() as u32);
    }

    fn clear(&mut self) {
        self.followers.clear();
        self.ends.clear();
    }
}

/// Second model for literals of machine code and other binary data: bit trees in the context
/// of the byte two before and the class of the byte before, whose nodes start from the
/// order-1 model's probability when first visited. Each bit's probability is half the average
/// of both models and half an adaptive table indexed by the two (quantized): the byte two
/// back says much about x86 code and tables of fixed-size records, and the table learns how
/// far to trust each. With order-2 contexts, a node starts from what followed its byte pair
/// in a sample of the base instead, where the pair occurs there: a delta codes too few
/// literals to learn order-2 statistics, and the base is the best dictionary there is
/// (fair3 tuning, all text mixed at level 5: −1.9% against −0.9% unseeded).
#[derive(Clone, Debug)]
struct Mix {
    slot: Tables,
    /// Contexts of both bytes before (text) instead.
    order2: bool,
    /// Cells per table and the mask of a cell's index: with order-2 contexts only the plain
    /// tree, which matched literals share (a third of the memory: order-2 contexts are many).
    width: usize,
    mask: usize,
    probs: Vec<Prob>,
    table: Vec<u16>,
    /// Whether order-2 nodes start from what followed their byte pair in the base sample.
    seeded: bool,
    /// For a base larger than its sample (without the context-mixing model), what followed
    /// each byte pair of the sample ([`LitCoder::seed_from`]), at the pair's place in the
    /// order-1 model's followers: grouped by the pair's first byte, those with a byte after
    /// them in their piece first (up to `group_end`). A group is sorted by second byte on its
    /// first use, into `sorted`, with the start of each second byte's run in `runs`.
    thirds: Vec<u8>,
    sorted: Vec<u8>,
    group_start: [u16; 257],
    group_end: [u16; 256],
    /// Per first byte, one plus the index of its group's runs.
    run_slot: [u16; 256],
    runs: Vec<[u16; 257]>,
    /// Otherwise (or with the context-mixing model), what followed byte pairs in the sample:
    /// entries `pair << 8 | follower` grouped by hash buckets (`O2_BUCKET_BITS`).
    sample: Vec<u32>,
    /// With the context-mixing model, the same for the sample's three-byte contexts (those
    /// with a byte before the pair in its piece): entries `(third << 16 | pair) << 8 |
    /// follower` grouped by hash buckets (`O3_BUCKET_BITS`) in `sample3` and `bucket3_start`.
    sample3: Vec<u32>,
    bucket3_start: Vec<u32>,
    bucket_start: Vec<u32>,
    /// Per table, the followers of its pair in the sample, which its nodes start from; empty
    /// without a sample.
    seeds: Seeds,
    /// The context-mixing model of level 6 text, which replaces the mixing table.
    cm: Option<Box<crate::cm::Cm>>,
}

/// One base sample's immutable index, kept only while an encoder compares its codings.
#[cfg(feature = "std")]
struct SampleIndex {
    lengths: Vec<usize>,
    bytes: Vec<u8>,
    sample: Vec<u32>,
    sample3: Vec<u32>,
    bucket_start: Vec<u32>,
    bucket3_start: Vec<u32>,
}

#[cfg(feature = "std")]
std::thread_local! {
    // The flag has no destructor: decoders and lower levels never register the cache's.
    static CACHING_SAMPLES: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static SAMPLES_USED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    static SAMPLES: core::cell::RefCell<Option<Box<[Option<SampleIndex>; 2]>>> = const { core::cell::RefCell::new(None) };
}

/// A scope in which repeated codings may reuse their base sample's index.
#[derive(Debug)]
pub(crate) struct SampleScope(bool);

impl Drop for SampleScope {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        if self.0 {
            if SAMPLES_USED.replace(false) {
                SAMPLES.with_borrow_mut(|s| *s = None);
            }
            CACHING_SAMPLES.set(false);
        }
        #[cfg(not(feature = "std"))]
        let _ = self.0;
    }
}

/// Keeps the two indexes (with and without order 3) across level 6's coding trials, and
/// drops them on return, also on panic. Other levels and decoders keep no sample cache.
pub(crate) fn cache_samples(on: bool) -> SampleScope {
    #[cfg(feature = "std")]
    return SampleScope(on && !CACHING_SAMPLES.replace(true));
    #[cfg(not(feature = "std"))]
    SampleScope({ let _ = on; false })
}

/// Whether this encode has a sample cache, without touching its allocation.
pub(crate) fn caching_samples() -> bool {
    #[cfg(feature = "std")]
    return CACHING_SAMPLES.get();
    #[cfg(not(feature = "std"))]
    false
}

#[cfg(feature = "std")]
impl SampleIndex {
    fn same(&self, pieces: &[(&[u8], usize)]) -> bool {
        if self.lengths.len() != pieces.len() || self.lengths.iter().zip(pieces).any(|(&n, p)| n != p.1) {
            return false;
        }
        let mut at = 0;
        pieces.iter().all(|&(c, n)| {
            let read = &c[..(n + 2).min(c.len())];
            let same = self.bytes.get(at..at + read.len()) == Some(read);
            at += read.len();
            same
        }) && at == self.bytes.len()
    }

    fn of(mix: &Mix, pieces: &[(&[u8], usize)]) -> Self {
        let mut bytes = Vec::with_capacity(pieces.iter().map(|&(c, n)| (n + 2).min(c.len())).sum());
        for &(c, n) in pieces {
            bytes.extend_from_slice(&c[..(n + 2).min(c.len())]);
        }
        Self {
            lengths: pieces.iter().map(|p| p.1).collect(),
            bytes,
            sample: mix.sample.clone(),
            sample3: mix.sample3.clone(),
            bucket_start: mix.bucket_start.clone(),
            bucket3_start: mix.bucket3_start.clone(),
        }
    }

    fn copy_to(&self, mix: &mut Mix) {
        mix.sample.clone_from(&self.sample);
        mix.sample3.clone_from(&self.sample3);
        mix.bucket_start.clone_from(&self.bucket_start);
        mix.bucket3_start.clone_from(&self.bucket3_start);
    }
}

/// The buffers of a [`Mix`], for a new one to reuse.
#[derive(Default)]
struct MixBuffers {
    slot: (Vec<(u32, u32)>, Vec<u32>),
    probs: Vec<Prob>,
    table: Vec<u16>,
    thirds: Vec<u8>,
    sorted: Vec<u8>,
    runs: Vec<[u16; 257]>,
    sample: Vec<u32>,
    sample3: Vec<u32>,
    bucket3_start: Vec<u32>,
    bucket_start: Vec<u32>,
    seeds: Seeds,
}

impl Mix {
    fn new(order2: bool, cm: bool, len: usize) -> Self {
        Self::in_buffers(MixBuffers::default(), order2, cm, len)
    }

    /// Makes this model as [`Mix::new`] makes it, keeping the memory of its tables.
    fn renew(&mut self, order2: bool, cm: bool, len: usize) {
        use core::mem::take;
        let buffers = MixBuffers {
            slot: self.slot.take(),
            probs: take(&mut self.probs),
            table: take(&mut self.table),
            thirds: take(&mut self.thirds),
            sorted: take(&mut self.sorted),
            runs: take(&mut self.runs),
            sample: take(&mut self.sample),
            sample3: take(&mut self.sample3),
            bucket3_start: take(&mut self.bucket3_start),
            bucket_start: take(&mut self.bucket_start),
            seeds: take(&mut self.seeds),
        };
        *self = Self::in_buffers(buffers, order2, cm, len);
    }

    /// [`Mix::new`] in `b` (emptied: their contents are not looked at).
    fn in_buffers(mut b: MixBuffers, order2: bool, cm: bool, len: usize) -> Self {
        let q = 1usize << (crate::rc::PROB_BITS - MIX_SHIFT);
        let half = 1u32 << (MIX_SHIFT - 1);
        b.table.clear();
        #[allow(clippy::cast_possible_truncation)]
        b.table.extend((0..MIX_CELLS).map(|cell| {
            let (a, b) = ((cell / q) % q, cell % q);
            let a = ((a as u32) << MIX_SHIFT) + half;
            let b = ((b as u32) << MIX_SHIFT) + half;
            (u32::midpoint(a, b) << (16 - crate::rc::PROB_BITS)) as u16
        }));
        // All tables there can be, as for the order-1 model.
        b.probs.clear();
        b.probs.reserve(LIT_TABLE * 256 * MIX_CLASSES);
        for v in [&mut b.thirds, &mut b.sorted] {
            v.clear();
        }
        for v in [&mut b.sample, &mut b.sample3, &mut b.bucket3_start, &mut b.bucket_start] {
            v.clear();
        }
        b.runs.clear();
        b.seeds.clear();
        Self {
            slot: Tables::renew(b.slot, if order2 { 1 << 16 } else { 256 * MIX_CLASSES }),
            order2,
            width: if order2 { 0x100 } else { LIT_TABLE },
            mask: if order2 { 0xff } else { 0x3ff },
            probs: b.probs,
            table: b.table,
            seeded: false,
            thirds: b.thirds,
            sorted: b.sorted,
            group_start: [0; 257],
            group_end: [0; 256],
            run_slot: [0; 256],
            runs: b.runs,
            sample: b.sample,
            sample3: b.sample3,
            bucket3_start: b.bucket3_start,
            bucket_start: b.bucket_start,
            seeds: b.seeds,
            #[cfg(feature = "cm")]
            cm: cm.then(|| Box::new(crate::cm::Cm::new(len))),
            // Never asked for without the feature (`InlineModels`).
            #[cfg(not(feature = "cm"))]
            cm: {
                let _ = (cm, len);
                None
            },
        }
    }

    /// Bucket of the byte pair `pair` in the sample index.
    #[inline]
    fn bucket(pair: u32) -> usize {
        (pair.wrapping_mul(0x9e37_79b1) >> (32 - O2_BUCKET_BITS)) as usize
    }

    /// Indexes what followed each byte pair in `chunks` (a whole base, or for the context-mixing
    /// model), and with it what followed three bytes.
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)]
    fn index_sample<'a>(&mut self, chunks: impl Iterator<Item = &'a [u8]>) {
        // Counted in `u16`: no more triples than byte pairs of the wide order-1 sample. With
        // the context-mixing model, the triples with a byte before them in their piece are
        // also indexed by all three bytes. Two passes over plain slices for both indexes (an
        // iterator chain per pass took 0.85 ms per delta).
        let mut budget = O1_WIDE_SAMPLE;
        let pieces: Vec<(&[u8], usize)> = chunks
            .map_while(|c| {
                (budget > 0).then(|| {
                    let n = c.len().saturating_sub(2).min(budget);
                    budget -= n;
                    (c, n)
                })
            })
            .collect();
        let cm = self.cm.is_some();
        let pair_at = |c: &[u8], i: usize| u32::from(c[i + 1]) << 8 | u32::from(c[i]);
        // Fresh, not reused: of a length the loops below know, their bounds checks go.
        let mut start = vec![0u32; (1 << O2_BUCKET_BITS) + 1];
        let mut start3 = vec![0u32; if cm { (1 << O3_BUCKET_BITS) + 1 } else { 0 }];
        for &(c, n) in &pieces {
            for i in 0..n {
                let pair = pair_at(c, i);
                start[Self::bucket(pair) + 1] += 1;
                if cm && i > 0 {
                    start3[Self::bucket3(u32::from(c[i - 1]) << 16 | pair) + 1] += 1;
                }
            }
        }
        for i in 1..start.len() {
            start[i] += start[i - 1];
        }
        for i in 1..start3.len() {
            start3[i] += start3[i - 1];
        }
        let (mut fill, mut fill3) = (start.clone(), start3.clone());
        let mut sample = vec![0u32; start[1 << O2_BUCKET_BITS] as usize];
        let mut sample3 = vec![0u32; start3.last().copied().unwrap_or(0) as usize];
        for &(c, n) in &pieces {
            for i in 0..n {
                let pair = pair_at(c, i);
                let follower = u32::from(c[i + 2]);
                let at = &mut fill[Self::bucket(pair)];
                sample[*at as usize] = pair << 8 | follower;
                *at += 1;
                if cm && i > 0 {
                    let ctx = u32::from(c[i - 1]) << 16 | pair;
                    let at = &mut fill3[Self::bucket3(ctx)];
                    sample3[*at as usize] = ctx << 8 | follower;
                    *at += 1;
                }
            }
        }
        self.sample = sample;
        self.bucket_start = start;
        self.sample3 = sample3;
        self.bucket3_start = start3;
    }

    #[cfg(feature = "std")]
    fn cached_index_sample<'a>(&mut self, chunks: impl Iterator<Item = &'a [u8]> + Clone) {
        let mut budget = O1_WIDE_SAMPLE;
        let pieces: Vec<_> = chunks.clone().map_while(|c| {
            (budget > 0).then(|| {
                let n = c.len().saturating_sub(2).min(budget);
                budget -= n;
                (c, n)
            })
        }).collect();
        let cm = usize::from(self.cm.is_some());
        SAMPLES_USED.set(true);
        if SAMPLES.with_borrow(|s| {
            s.as_ref().and_then(|s| s[cm].as_ref()).is_some_and(|index| {
                if !index.same(&pieces) {
                    return false;
                }
                index.copy_to(self);
                true
            })
        }) {
            return;
        }
        self.index_sample(chunks);
        SAMPLES.with_borrow_mut(|s| s.get_or_insert_with(|| Box::new([None, None]))[cm] = Some(SampleIndex::of(self, &pieces)));
    }

    /// Bucket of the three-byte context `ctx` in the order-3 sample index.
    #[inline]
    fn bucket3(ctx: u32) -> usize {
        (ctx.wrapping_mul(0x9e37_79b1) >> (32 - O3_BUCKET_BITS)) as usize
    }

    /// Start of the table for the bytes `before` and `earlier` (two before), allocating it on
    /// first use (`followers`: the order-1 model's, [`LitCoder::seed_from`]).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn table_index(&mut self, before: u8, earlier: u8, followers: &[u8]) -> usize {
        let ctx = if self.order2 {
            usize::from(before) << 8 | usize::from(earlier)
        } else {
            usize::from(earlier) * MIX_CLASSES + usize::from(MIX_CLASS[usize::from(before)])
        };
        let (n, new) = self.slot.number(ctx);
        if !new {
            return n * self.width;
        }
        let start = self.probs.len();
        // Tables are added only here, numbered in order: the number is the old directory's.
        debug_assert_eq!(start, n * self.width);
        self.probs.resize(start + self.width, 0);
        if self.seeded {
            if self.bucket_start.is_empty() {
                self.seed_followers(before, earlier, followers);
            } else {
                let pair = u32::from(before) << 8 | u32::from(earlier);
                let b = Self::bucket(pair);
                let bucket = &self.sample[self.bucket_start[b] as usize..self.bucket_start[b + 1] as usize];
                self.seeds.push(bucket.iter().filter(|&&e| e >> 8 == pair).map(|&e| e as u8));
            }
        }
        start
    }

    /// Appends what followed the bytes `earlier`, `before` in the sample to the seeds.
    #[cold]
    #[allow(clippy::cast_possible_truncation)]
    fn seed_followers(&mut self, before: u8, earlier: u8, followers: &[u8]) {
        let e = usize::from(earlier);
        let from = usize::from(self.group_start[e]);
        if self.run_slot[e] == 0 {
            // Counting sort of the group by second byte (no more than `O1_WIDE_SAMPLE`).
            let group = &followers[from..usize::from(self.group_end[e])];
            if self.sorted.is_empty() {
                self.sorted = zeroed(core::mem::take(&mut self.sorted), self.thirds.len());
            }
            let (thirds, sorted) = (&self.thirds[from..], &mut self.sorted[from..]);
            let runs = if group.len() >= LANES_FROM {
                Self::sort_group::<4>(group, thirds, sorted)
            } else {
                Self::sort_group::<1>(group, thirds, sorted)
            };
            self.runs.push(runs);
            self.run_slot[e] = self.runs.len() as u16;
        }
        let runs = &self.runs[usize::from(self.run_slot[e]) - 1];
        let b = usize::from(before);
        self.seeds.push(self.sorted[from + usize::from(runs[b])..from + usize::from(runs[b + 1])].iter().copied());
    }

    /// Sorts the bytes after the pairs of a group, `thirds`, by the pairs' second bytes, `group`,
    /// into `sorted`, in `L` lanes of an equal part each (the last one also takes the rest):
    /// in one, runs of one byte would chain each count's update on the one before. The start
    /// of each second byte's run.
    #[allow(clippy::cast_possible_truncation)]
    fn sort_group<const L: usize>(group: &[u8], thirds: &[u8], sorted: &mut [u8]) -> [u16; 257] {
        let part = group.len() / L;
        let mut counts = [[0u16; 256]; L];
        for k in 0..part {
            for (l, c) in counts.iter_mut().enumerate() {
                c[usize::from(group[l * part + k])] += 1;
            }
        }
        for &b in &group[L * part..] {
            counts[L - 1][usize::from(b)] += 1;
        }
        let mut runs = [0u16; 257];
        let mut fill = [[0u16; 256]; L];
        for b in 0..256 {
            let mut at = runs[b];
            for (f, c) in fill.iter_mut().zip(&counts) {
                f[b] = at;
                at += c[b];
            }
            runs[b + 1] = at;
        }
        for k in 0..part {
            for (l, f) in fill.iter_mut().enumerate() {
                let at = &mut f[usize::from(group[l * part + k])];
                sorted[usize::from(*at)] = thirds[l * part + k];
                *at += 1;
            }
        }
        for k in L * part..group.len() {
            let at = &mut fill[L - 1][usize::from(group[k])];
            sorted[usize::from(*at)] = thirds[k];
            *at += 1;
        }
        runs
    }

    /// What followed the bytes three before (lowest of `older`), `earlier` and `before` in
    /// the sample, into `out`.
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::cast_possible_truncation)]
    fn order3_followers(&self, (before, earlier, older): (u8, u8, u64), out: &mut Vec<u8>) {
        let ctx = u32::from(older as u8) << 16 | u32::from(before) << 8 | u32::from(earlier);
        let b = Self::bucket3(ctx);
        let range = self.bucket3_start.get(b).copied().unwrap_or(0) as usize
            ..self.bucket3_start.get(b + 1).copied().unwrap_or(0) as usize;
        out.extend(self.sample3[range].iter().filter(|&&e| e >> 8 == ctx).map(|&e| e as u8));
    }

    /// A node's first value: from the sample's `followers` of its pair (sorted) where there
    /// are some, else the order-1 node's probability `p1`, as if never updated.
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    fn seed(followers: Option<&[u8]>, index: usize, p1: u32) -> Prob {
        let Some(followers) = followers else {
            return mix_seed(p1);
        };
        let node = index & 0xff;
        // The order-1 node knows a literal almost never equals the match byte.
        if index >= 0x100 && node >= 0x80 {
            return mix_seed(p1);
        }
        let depth = (node as u32).ilog2();
        let width = 256usize >> depth;
        let lo = (node - (1 << depth)) * width;
        // Followers below `x`: at most `O1_WIDE_SAMPLE`, which fits u32.
        let below = |x: usize| followers.partition_point(|&f| usize::from(f) < x) as u32;
        let first = below(lo);
        let total = below(lo + width) - first;
        if total == 0 {
            return mix_seed(p1);
        }
        let zeros = below(lo + width / 2) - first;
        let p = ((zeros << crate::rc::PROB_BITS) + O2_SEED_WEIGHT * p1) / (total + O2_SEED_WEIGHT);
        let one = 1u32 << crate::rc::PROB_BITS;
        crate::rc::make_prob(p.clamp(one / 128, one - one / 128) as u16, total.min(O2_SEED_COUNT) as u16)
    }

    /// The seed followers of the table at `t` (an index into `probs`).
    #[inline(always)]
    fn seeds_of(&self, t: usize) -> Option<&[u8]> {
        self.seeds.of(t / self.width)
    }

    /// The cell of the table for the two quantized probabilities `p1`, `p2` (out of
    /// `PROB_ONE`) of a bit, matched or not.
    #[inline(always)]
    fn cell(matched: bool, p1: u32, p2: u32) -> usize {
        let q = crate::rc::PROB_BITS - MIX_SHIFT;
        ((usize::from(matched) << q | (p1 >> MIX_SHIFT) as usize) << q) | (p2 >> MIX_SHIFT) as usize
    }

    /// The probability of a zero from `p1` and `p2` and the table's `cell`.
    #[inline(always)]
    fn mixed(p1: u32, p2: u32, cell: u16) -> u32 {
        let table = u32::from(cell) >> (16 - crate::rc::PROB_BITS);
        u32::midpoint(table, u32::midpoint(p1, p2)).clamp(1, (1 << crate::rc::PROB_BITS) - 1)
    }

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    fn learn(cell: &mut u16, bit: bool) {
        // Without a branch: the bits of binary literals are hard to predict.
        let c = u32::from(*cell);
        let mask = u32::from(bit).wrapping_neg();
        let up = (0xffff - c) >> MIX_RATE;
        let down = c >> MIX_RATE;
        *cell = c.wrapping_add(up & !mask).wrapping_sub(down & mask) as u16;
    }
}

/// A second-model node's first value: the order-1 node's probability, as if never updated.
#[inline(always)]
fn mix_seed(p1: u32) -> Prob {
    #[allow(clippy::cast_possible_truncation)]
    crate::rc::make_prob(p1 as u16, 0)
}

/// The cumulative seed weights of one context.
struct Weights<'a> {
    own: &'a [u16; 257],
    o0: &'a [u64; 257],
    prior: &'static [u8; 514],
    own_shift: u32,
    prior_shift: u32,
}

/// The cumulative byte weights a tree of context `ctx` starts from: its place's in ARM64 code.
#[inline]
fn lane_weights<'a>(lanes: Option<&'a [[u64; 257]; 4]>, o0: &'a [u64; 257], ctx: u16) -> &'a [u64; 257] {
    match (lanes, usize::from(ctx >> 8)) {
        (Some(lanes), lane @ 1..=4) => &lanes[lane - 1],
        _ => o0,
    }
}

impl Weights<'_> {
    /// The weight of byte values below `x`.
    #[inline]
    fn at(&self, x: usize) -> u64 {
        let prior = u64::from(crate::lit_prior::below(self.prior, x));
        (u64::from(self.own[x]) << (O0_SCALE - self.own_shift)) + self.o0[x] + (prior << self.prior_shift)
    }
}

/// Counts `bytes`, which start at offset `at` of their chunk, by their place in four.
fn count_lanes(counts: &mut [[u32; 256]; 4], bytes: &[u8], at: usize) {
    let lead = ((4 - at % 4) % 4).min(bytes.len());
    for (k, &b) in bytes[..lead].iter().enumerate() {
        counts[(at + k) % 4][usize::from(b)] += 1;
    }
    let (quads, rest) = bytes[lead..].as_chunks::<4>();
    for q in quads {
        counts[0][usize::from(q[0])] += 1;
        counts[1][usize::from(q[1])] += 1;
        counts[2][usize::from(q[2])] += 1;
        counts[3][usize::from(q[3])] += 1;
    }
    for (l, &b) in rest.iter().enumerate() {
        counts[l][usize::from(b)] += 1;
    }
}

impl LitCoder {
    pub(crate) fn new() -> Self {
        Self::with_buffers(Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), None)
    }

    /// A new coder in the given buffers (emptied: their contents are not looked at).
    fn with_buffers(
        slot: Vec<u16>,
        mut probs: Vec<Prob>,
        mut contexts: Vec<u16>,
        mut o1_next: Vec<u8>,
        mut own: Vec<[u16; 257]>,
        spare_mix: Option<Box<Mix>>,
    ) -> Self {
        let slot = zeroed(slot, LIT_SLOTS);
        probs.clear();
        contexts.clear();
        o1_next.clear();
        own.clear();
        Self { slot, probs, contexts, o1_next, own, spare_mix, ..Self::unallocated() }
    }

    /// A coder without memory, only to be replaced.
    pub(crate) fn unallocated() -> Self {
        Self {
            slot: Vec::new(),
            probs: Vec::new(),
            contexts: Vec::new(),
            o0: [0; 257],
            lanes: None,
            o1_next: Vec::new(),
            o1_start: [0; 257],
            own_slot: [0; 256],
            own: Vec::new(),
            own_shift: 0,
            prior_shift: PRIOR_SHIFT,
            seeded: false,
            mix: None,
            spare_mix: None,
        }
    }

    /// This coder as [`LitCoder::new`] makes it, keeping the memory of its tables for the next
    /// delta: its context tables (reserved for all contexts there can be) are a decode's largest
    /// allocation.
    pub(crate) fn renewed(self) -> Self {
        Self::with_buffers(self.slot, self.probs, self.contexts, self.o1_next, self.own, self.mix.or(self.spare_mix))
    }

    /// Mixes in the second model of binary literals ([`Mix`]).
    pub(crate) fn mix_binary(&mut self, order2: bool, cm: bool, len: usize) {
        self.mix = Some(match self.spare_mix.take() {
            Some(mut mix) => {
                mix.renew(order2, cm, len);
                mix
            }
            None => Box::new(Mix::new(order2, cm, len)),
        });
    }

    /// The existing mixed model with decoder-only packed CM storage. Construct the
    /// ordinary model without CM first, so every non-CM constructor remains shared.
    pub(crate) fn mix_binary_decoding(&mut self, order2: bool, len: usize) {
        self.mix_binary(order2, false, len);
        #[cfg(feature = "cm")]
        if let Some(mix) = self.mix.as_deref_mut() {
            mix.cm = Some(Box::new(crate::cm::Cm::decoding(len)));
        }
    }

    /// Whether the second model has order-2 contexts (text).
    pub(crate) fn mixes_order2(&self) -> bool {
        self.mix.as_ref().is_some_and(|m| m.order2)
    }

    /// Whether the second model is the context-mixing one (research counters).
    #[cfg(feature = "knobs")]
    pub(crate) fn mixes_cm(&self) -> bool {
        self.mix.as_ref().is_some_and(|m| m.cm.is_some())
    }

    /// Whether literals are coded with the second model of binary literals.
    #[inline]
    pub(crate) fn mixes(&self) -> bool {
        self.mix.is_some()
    }

    pub(crate) fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Learns byte statistics from `chunks` of the base to start new contexts from. Byte
    /// frequencies use all of them, byte pairs only the first `O1_SAMPLE` bytes, or with
    /// `wide` all (`O1_WIDE_SAMPLE`) at less weight; with `wide`, the second model's order-2
    /// nodes also start from what followed each byte pair (and three bytes, with context
    /// mixing) in `chunks`.
    /// With `lanes` (chunks start at multiples of four), byte frequencies are also kept per
    /// place in four.
    pub(crate) fn seed_from<'a>(&mut self, chunks: impl Iterator<Item = &'a [u8]> + Clone, lanes: bool, wide: bool) {
        self.seed_from_with::<false>(chunks, lanes, wide);
    }

    /// Encoder seeding, with the sample's index reused inside [`cache_samples`].
    pub(crate) fn seed_encoder_from<'a>(&mut self, chunks: impl Iterator<Item = &'a [u8]> + Clone, lanes: bool, wide: bool) {
        self.seed_from_with::<true>(chunks, lanes, wide);
    }

    fn seed_from_with<'a, const ENCODING: bool>(&mut self, chunks: impl Iterator<Item = &'a [u8]> + Clone, lanes: bool, wide: bool) {
        let mut pair_chunks: Vec<&[u8]> = Vec::with_capacity(4);
        let mut budget = if wide { O1_WIDE_SAMPLE } else { O1_SAMPLE };
        self.own_shift = if wide { WIDE_OWN_SHIFT } else { 0 };
        for c in chunks.clone() {
            if budget == 0 {
                break;
            }
            let take = c.len().min(budget + 1);
            budget = budget.saturating_sub(take.saturating_sub(1));
            pair_chunks.push(&c[..take]);
        }
        // Bytes are counted in one pass: those of the pairs first, whose counts less each
        // piece's last byte are the pairs' first bytes, then the rest.
        let mut lane_counts = [[0u32; 256]; 4];
        for chunk in &pair_chunks {
            count_lanes(&mut lane_counts, chunk, 0);
        }
        let mut firsts: [u32; 256] = core::array::from_fn(|b| {
            lane_counts[0][b] + lane_counts[1][b] + lane_counts[2][b] + lane_counts[3][b]
        });
        for chunk in &pair_chunks {
            if let Some(&last) = chunk.last() {
                firsts[usize::from(last)] -= 1;
            }
        }
        let mut start = [0u16; 257];
        #[allow(clippy::cast_possible_truncation)]
        for (s, &n) in start[1..].iter_mut().zip(&firsts) {
            // No more than `O1_WIDE_SAMPLE` pairs.
            *s = n as u16;
        }
        for i in 1..257 {
            start[i] += start[i - 1];
        }
        let next = self.scatter_pairs::<ENCODING>(&pair_chunks, chunks.clone(), &start, wide);
        for (k, chunk) in chunks.enumerate() {
            let taken = pair_chunks.get(k).map_or(0, |c| c.len());
            count_lanes(&mut lane_counts, &chunk[taken..], taken);
        }
        let o0: [u64; 256] = core::array::from_fn(|b| {
            u64::from(lane_counts[0][b] + lane_counts[1][b] + lane_counts[2][b] + lane_counts[3][b])
        });
        Self::cumulate(&o0, &mut self.o0);
        self.lanes = lanes.then(|| {
            Box::new(core::array::from_fn(|l| {
                let counts: [u64; 256] = core::array::from_fn(|b| u64::from(lane_counts[l][b]));
                let mut cumulative = [0; 257];
                Self::cumulate(&counts, &mut cumulative);
                cumulative
            }))
        });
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

    /// What followed each byte of the pairs `pair_chunks` (prefixes of `chunks`), grouped by
    /// byte from `start`; with `wide`, the second model's order-2 seeds from them.
    fn scatter_pairs<'a, const ENCODING: bool>(
        &mut self,
        pair_chunks: &[&[u8]],
        chunks: impl Iterator<Item = &'a [u8]> + Clone,
        start: &[u16; 257],
        wide: bool,
    ) -> Vec<u8> {
        // With order-2 contexts from pieces of a larger base (and no context mixing), the pairs
        // that have a byte after them in their piece (all but the last, of no more pieces than
        // byte pairs of the wide sample) also keep that byte, at the start of their group; the
        // others go to its end. A whole base is indexed instead: its index costs as much as
        // the base is long, where the groups a delta uses cost about 1K instructions each.
        let order2 = wide && pair_chunks.len() > 1 && self.mix.as_ref().is_some_and(|m| m.order2 && m.cm.is_none());
        let mut fill = *start;
        let mut end: [u16; 256] = core::array::from_fn(|b| start[b + 1]);
        let mut next = zeroed(core::mem::take(&mut self.o1_next), usize::from(start[256]));
        let thirds = self.mix.as_deref_mut().map(|m| core::mem::take(&mut m.thirds)).unwrap_or_default();
        let mut thirds = zeroed(thirds, if order2 { next.len() } else { 0 });
        let mut budget = O1_WIDE_SAMPLE;
        for (chunk, piece) in pair_chunks.iter().zip(chunks.clone()) {
            let triples = if order2 { piece.len().saturating_sub(2).min(budget) } else { 0 };
            budget -= triples;
            let pairs = chunk.iter().zip(chunk.get(1..).unwrap_or_default());
            if !order2 {
                for (&prev, &b) in pairs {
                    let at = &mut fill[usize::from(prev)];
                    next[usize::from(*at)] = b;
                    *at += 1;
                }
                continue;
            }
            let (with, rest) = chunk.split_at(triples.min(chunk.len()));
            let (seconds, after) = (chunk.get(1..).unwrap_or_default(), piece.get(2..).unwrap_or_default());
            for ((&prev, &b), &third) in with.iter().zip(seconds).zip(after) {
                let at = &mut fill[usize::from(prev)];
                next[usize::from(*at)] = b;
                thirds[usize::from(*at)] = third;
                *at += 1;
            }
            for (&prev, &b) in rest.iter().zip(chunk.get(triples + 1..).unwrap_or_default()) {
                let at = &mut end[usize::from(prev)];
                *at -= 1;
                next[usize::from(*at)] = b;
            }
        }
        if let Some(mix) = self.mix.as_deref_mut().filter(|m| wide && m.order2) {
            mix.seeded = true;
            // Room for the seeds of as many tables as `probs` has, and for the most followers
            // there are (only those in use are touched).
            mix.seeds.ends.reserve(mix.probs.capacity() / mix.width);
            mix.seeds.followers.reserve(O1_WIDE_SAMPLE);
            if order2 {
                mix.group_start = *start;
                mix.group_end = core::array::from_fn(|b| fill[b]);
            } else {
                #[cfg(feature = "std")]
                if ENCODING && CACHING_SAMPLES.get() {
                    mix.cached_index_sample(chunks);
                } else {
                    mix.index_sample(chunks);
                }
                #[cfg(not(feature = "std"))]
                mix.index_sample(chunks);
            }
        }
        if let Some(mix) = self.mix.as_deref_mut() {
            mix.thirds = thirds;
        }
        next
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

    /// Cumulative seed weights of byte `counts`, `SEED_STRENGTH` observations in all.
    fn cumulate(counts: &[u64; 256], cumulative: &mut [u64; 257]) {
        let total: u64 = counts.iter().sum();
        let scale = (1u64 << (O0_SCALE + 32)) / (2 * total + 256);
        let mut sum = 0;
        for (c, &count) in cumulative[1..].iter_mut().zip(counts) {
            sum += SEED_STRENGTH * (((count * 2 + 1) * scale) >> 32);
            *c = sum;
        }
    }

    fn weights<'a>(&'a self, ctx: u16, own: &'a [u16; 257]) -> Weights<'a> {
        Weights {
            own,
            o0: lane_weights(self.lanes.as_deref(), &self.o0, ctx),
            prior: crate::lit_prior::row(usize::from(ctx & 0xff)),
            own_shift: self.own_shift,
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

    pub(crate) fn prepare(&mut self, key: u16) {
        self.table_index(key);
    }

    /// Start of the table for the context `key` (the byte before, and in the high byte the
    /// x86 field slot), allocating it on first use. Seeds depend on the byte before only.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn table_index(&mut self, key: u16) -> usize {
        let ctx = key;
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
    pub(crate) fn encode(&mut self, enc: &mut Encoder, key: u16, byte: u8, matched: Option<u8>) {
        let t = self.table_index(key);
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

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn decode(&mut self, dec: &mut Decoder<'_>, key: u16, matched: Option<u8>) -> u8 {
        let t = self.table_index(key);
        let ctx = self.contexts[t];
        let sums = Weights {
            own: &self.own[usize::from(self.own_slot[usize::from(ctx & 0xff)]) - 1],
            o0: lane_weights(self.lanes.as_deref(), &self.o0, ctx),
            prior: crate::lit_prior::row(usize::from(ctx & 0xff)),
            own_shift: self.own_shift,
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

    /// [`LitCoder::encode`] with the second model mixed in (`earlier` is the byte two
    /// before, `older` the eight before it, nearest lowest).
    #[inline]
    pub(crate) fn encode_mixed(
        &mut self,
        enc: &mut Encoder,
        key: u16,
        (before, earlier, older): (u8, u8, u64),
        byte: u8,
        matched: Option<u8>,
    ) {
        let t = self.table_index(key);
        let Some(mut mix) = self.mix.take() else {
            return self.encode(enc, key, byte, matched);
        };
        let t2 = mix.table_index(before, earlier, &self.o1_next);
        if mix.cm.is_some() {
            self.code_cm::<false>(&mut mix, (t, t2), (before, earlier, older), matched, |p, i| {
                let bit = (byte >> i) & 1 == 1;
                enc.bit_at(p, bit);
                bit
            });
            self.mix = Some(mix);
            return;
        }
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
            let first = self.prob(t, index);
            let p1 = crate::rc::get(*first);
            crate::rc::update(first, bit != 0);
            let at = t2 + (index & mix.mask);
            if mix.probs[at] == 0 {
                mix.probs[at] = Mix::seed(mix.seeds_of(t2), index, p1);
            }
            let second = &mut mix.probs[at];
            let p2 = crate::rc::get(*second);
            crate::rc::update(second, bit != 0);
            let cell = &mut mix.table[Mix::cell(index >= 0x100, p1, p2)];
            enc.bit_at(Mix::mixed(p1, p2, *cell), bit != 0);
            Mix::learn(cell, bit != 0);
            node = (node << 1) | bit;
        }
        self.mix = Some(mix);
    }

    /// [`LitCoder::decode`] with the second model mixed in (`earlier` is the byte two before).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn decode_mixed(
        &mut self,
        dec: &mut Decoder<'_>,
        key: u16,
        (before, earlier, older): (u8, u8, u64),
        matched: Option<u8>,
    ) -> u8 {
        let t = self.table_index(key);
        if let Some(mut mix) = self.mix.take_if(|m| m.cm.is_some()) {
            let t2 = mix.table_index(before, earlier, &self.o1_next);
            let byte = self.code_cm::<true>(&mut mix, (t, t2), (before, earlier, older), matched, |p, _| {
                dec.bit_at(p)
            });
            self.mix = Some(mix);
            return byte;
        }
        let Some(mix) = self.mix.as_deref_mut() else {
            return self.decode(dec, key, matched);
        };
        let t2 = mix.table_index(before, earlier, &self.o1_next);
        let ctx = self.contexts[t];
        let sums = Weights {
            own: &self.own[usize::from(self.own_slot[usize::from(ctx & 0xff)]) - 1],
            o0: lane_weights(self.lanes.as_deref(), &self.o0, ctx),
            prior: crate::lit_prior::row(usize::from(ctx & 0xff)),
            own_shift: self.own_shift,
            prior_shift: self.prior_shift,
        };
        let (Some(probs), Some(probs2)) = (
            self.probs
                .get_mut(t * LIT_TABLE..)
                .and_then(<[Prob]>::first_chunk_mut::<LIT_TABLE>),
            mix.probs.get_mut(t2..t2 + mix.width),
        ) else {
            return 0;
        };
        let table = &mut mix.table;
        let seeds = mix.seeds.of(t2 / mix.width);
        let mask = mix.mask;
        let mut node = 1usize;
        if let Some(m) = matched.map(usize::from) {
            for i in (0..8).rev() {
                let mb = (m >> i) & 1;
                let index = 0x100 + (mb << 8) + node;
                let mut first = probs[index];
                if first == 0 {
                    first = Self::seed(&sums, index);
                }
                let p1 = crate::rc::get(first);
                let mut second = probs2[index & mask];
                if second == 0 {
                    second = Mix::seed(seeds, index, p1);
                }
                let p2 = crate::rc::get(second);
                let cell = Mix::cell(true, p1, p2);
                let bit = dec.bit_at(Mix::mixed(p1, p2, table[cell]));
                Mix::learn(&mut table[cell], bit);
                crate::rc::update(&mut first, bit);
                crate::rc::update(&mut second, bit);
                probs[index] = first;
                probs2[index & mask] = second;
                node = (node << 1) | usize::from(bit);
                if usize::from(bit) != mb {
                    break;
                }
            }
            if node >= 0x100 {
                return node as u8;
            }
        }
        let Some(probs2) = probs2.first_chunk_mut::<0x100>() else {
            return 0;
        };
        // Both trees' children are loaded before the bit that chooses between them is known.
        let mut first = probs[node];
        let mut second = probs2[node];
        loop {
            let children = [probs[(2 * node) & 0xff], probs[(2 * node + 1) & 0xff]];
            let children2 = [probs2[(2 * node) & 0xff], probs2[(2 * node + 1) & 0xff]];
            if first == 0 {
                first = Self::node_seed(&sums, node);
            }
            let p1 = crate::rc::get(first);
            if second == 0 {
                second = Mix::seed(seeds, node, p1);
            }
            let p2 = crate::rc::get(second);
            let cell = Mix::cell(false, p1, p2);
            let bit = dec.bit_at(Mix::mixed(p1, p2, table[cell]));
            Mix::learn(&mut table[cell], bit);
            crate::rc::update(&mut first, bit);
            crate::rc::update(&mut second, bit);
            probs[node] = first;
            probs2[node] = second;
            node = (node << 1) | usize::from(bit);
            if node >= 0x100 {
                return node as u8;
            }
            first = children[usize::from(bit)];
            second = children2[usize::from(bit)];
        }
    }

    /// [`LitCoder::price`] with the second model mixed in.
    #[inline]
    pub(crate) fn price_mixed(
        &mut self,
        key: u16,
        (before, earlier, older): (u8, u8, u64),
        byte: u8,
        matched: Option<u8>,
    ) -> u32 {
        let t = self.table_index(key);
        let Some(mut mix) = self.mix.take() else {
            return self.price(key, byte, matched);
        };
        let t2 = mix.table_index(before, earlier, &self.o1_next);
        if mix.cm.is_some() {
            let total = self.price_cm(&mut mix, (t, t2), (before, earlier, older), byte, matched);
            self.mix = Some(mix);
            return total;
        }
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
            let p1 = crate::rc::get(*self.prob(t, index));
            let second = mix.probs[t2 + (index & mix.mask)];
            let p2 = crate::rc::get(if second == 0 { Mix::seed(mix.seeds_of(t2), index, p1) } else { second });
            let cell = mix.table[Mix::cell(index >= 0x100, p1, p2)];
            total += crate::rc::price_of(Mix::mixed(p1, p2, cell), bit != 0);
            node = (node << 1) | bit;
        }
        self.mix = Some(mix);
        total
    }

    /// A literal with the context-mixing model ([`crate::cm`]) in the tables `t` (order 1) and
    /// `t2` (order 2) of the bytes before `ctx3`: `code` codes or decodes bit `i` (from the
    /// top) at its probability of a zero and returns it. Returns the byte.
    #[allow(clippy::cast_possible_truncation)]
    fn code_cm<const DECODING: bool>(
        &mut self,
        mix: &mut Mix,
        (t, t2): (usize, usize),
        ctx: (u8, u8, u64),
        matched: Option<u8>,
        mut code: impl FnMut(u32, usize) -> bool,
    ) -> u8 {
        let Some(mut cm) = mix.cm.take() else {
            return 0;
        };
        cm.begin(ctx);
        let mut node = 1usize;
        let mut matching = matched.map(usize::from);
        for i in (0..8).rev() {
            let index = match matching {
                Some(m) => 0x100 + (((m >> i) & 1) << 8) + node,
                None => node,
            };
            let p1 = crate::rc::get(*self.prob(t, index));
            let at = t2 + (index & mix.mask);
            let mut second = mix.probs[at];
            if second == 0 {
                second = Mix::seed(mix.seeds_of(t2), index, p1);
            }
            let prediction = cm.predict::<DECODING>(p1, crate::rc::get(second), index, |out| mix.order3_followers(ctx, out));
            let bit = code(prediction.p, i);
            cm.update(&prediction, bit);
            crate::rc::update(self.prob(t, index), bit);
            crate::rc::update(&mut second, bit);
            mix.probs[at] = second;
            if matching.is_some_and(|m| (m >> i) & 1 != usize::from(bit)) {
                matching = None;
            }
            node = (node << 1) | usize::from(bit);
        }
        mix.cm = Some(cm);
        node as u8
    }

    /// [`LitCoder::code_cm`]'s price of `byte`, learning nothing.
    fn price_cm(
        &mut self,
        mix: &mut Mix,
        (t, t2): (usize, usize),
        ctx: (u8, u8, u64),
        byte: u8,
        matched: Option<u8>,
    ) -> u32 {
        let Some(mut cm) = mix.cm.take() else {
            return 0;
        };
        cm.begin(ctx);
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
            let p1 = crate::rc::get(*self.prob(t, index));
            let second = mix.probs[t2 + (index & mix.mask)];
            let second = if second == 0 { Mix::seed(mix.seeds_of(t2), index, p1) } else { second };
            let prediction = cm.predict::<false>(p1, crate::rc::get(second), index, |out| mix.order3_followers(ctx, out));
            total += crate::rc::price_of(prediction.p, bit != 0);
            node = (node << 1) | bit;
        }
        mix.cm = Some(cm);
        total
    }

    /// Price of coding `byte` after `before`. Seeds the cells it reads, as coding them
    /// would: their seeds do not depend on what was coded before.
    #[inline]
    pub(crate) fn price(&mut self, key: u16, byte: u8, matched: Option<u8>) -> u32 {
        let t = self.table_index(key);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "std")]
    fn sample_cache_keys_include_bytes_and_piece_boundaries() {
        let data: Vec<u8> = (0..8192u32).flat_map(u32::to_le_bytes).collect();
        let changed: Vec<u8> = data.iter().map(|b| b ^ 1).collect();
        let pieces = [vec![&data[..]], vec![&data[..4096], &data[4096..]], vec![&changed[..]]];
        for cm in [false, cfg!(feature = "cm")] {
            let expected: Vec<_> = pieces.iter().map(|chunks| {
                let mut mix = Mix::new(true, cm, 2048);
                mix.index_sample(chunks.iter().copied());
                (mix.sample, mix.sample3, mix.bucket_start, mix.bucket3_start)
            }).collect();
            let scope = cache_samples(true);
            for k in [0, 0, 1, 1, 2, 2, 0] {
                let mut mix = Mix::new(true, cm, 2048);
                mix.cached_index_sample(pieces[k].iter().copied());
                assert_eq!((mix.sample, mix.sample3, mix.bucket_start, mix.bucket3_start), expected[k]);
            }
            drop(cache_samples(true));
            assert!(CACHING_SAMPLES.get());
            drop(scope);
            assert!(!CACHING_SAMPLES.get());
            assert!(SAMPLES.with_borrow(Option::is_none));
        }
    }

    #[test]
    #[cfg(feature = "std")]
    fn sample_cache_clears_on_panic() {
        assert!(std::panic::catch_unwind(|| {
            let _scope = cache_samples(true);
            let mut mix = Mix::new(true, false, 2048);
            mix.cached_index_sample(core::iter::once(&b"a base sample"[..]));
            panic!("end the coding early");
        }).is_err());
        assert!(!CACHING_SAMPLES.get());
        assert!(SAMPLES.with_borrow(Option::is_none));
    }

    fn sample(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        let mut out: Vec<u8> = Vec::with_capacity(len);
        for i in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Every third byte follows from the one two before it, as operands follow opcodes.
            #[allow(clippy::cast_possible_truncation)]
            let byte = if i % 3 == 2 {
                out[i - 2].wrapping_mul(7) ^ (state as u8 & 3)
            } else {
                (state >> 8) as u8 & 0x3f
            };
            out.push(byte);
        }
        out
    }

    #[test]
    fn mixed_literals_roundtrip_and_price_their_size() {
        let base = sample(4096, 99);
        let data = sample(20_000, 7);
        let matched = |i: usize| i.is_multiple_of(5).then(|| data[i] ^ 1);
        let mut coder = LitCoder::new();
        coder.seed_from([&base[..]].into_iter(), false, false);
        coder.mix_binary(false, false, 1 << 20);
        let mut plain = coder.clone();
        plain.mix = None;
        let mut enc = Encoder::new(Vec::new());
        let mut plain_enc = Encoder::new(Vec::new());
        let mut priced = 0u64;
        for (i, &b) in data.iter().enumerate() {
            let before = if i > 0 { data[i - 1] } else { 0 };
            let earlier = if i > 1 { data[i - 2] } else { 0 };
            let key = u16::from(before);
            priced += u64::from(coder.price_mixed(key, (before, earlier, 0), b, matched(i)));
            coder.encode_mixed(&mut enc, key, (before, earlier, 0), b, matched(i));
            plain.encode(&mut plain_enc, key, b, matched(i));
        }
        let out = enc.finish(0);
        let plain_out = plain_enc.finish(0);
        assert!(out.len() < plain_out.len() * 9 / 10, "{} vs {}", out.len(), plain_out.len());
        // Prices round near-certain bits up (the price table drops two bits of probability).
        let priced_bytes = priced >> (PRICE_FRAC + 3);
        assert!(
            priced_bytes.abs_diff(out.len() as u64) < out.len() as u64 / 10,
            "priced {priced_bytes} coded {}",
            out.len()
        );
        let mut coder = LitCoder::new();
        coder.seed_from([&base[..]].into_iter(), false, false);
        coder.mix_binary(false, false, 1 << 20);
        let mut dec = Decoder::new(&out);
        for (i, &b) in data.iter().enumerate() {
            let before = if i > 0 { data[i - 1] } else { 0 };
            let earlier = if i > 1 { data[i - 2] } else { 0 };
            let key = u16::from(before);
            let got = coder.decode_mixed(&mut dec, key, (before, earlier, 0), matched(i));
            assert_eq!(got, b, "byte {i}");
        }
    }

    /// Codes `data` with the order-2 mixed model, its nodes seeded from `base` or not, and
    /// checks it decodes; returns the coded size.
    fn order2_size(base: &[u8], data: &[u8], seeded: bool) -> usize {
        order2_size_with(base, data, seeded, false)
    }

    /// [`order2_size`], with context mixing if `cm`.
    fn order2_size_with(base: &[u8], data: &[u8], seeded: bool, cm: bool) -> usize {
        let fresh = || {
            let mut coder = LitCoder::new();
            coder.mix_binary(true, cm, 1 << 20);
            coder.seed_from(base.chunks(1024), false, seeded);
            coder
        };
        let matched = |i: usize| i.is_multiple_of(7).then(|| data[i] ^ 2);
        let context = |i: usize| {
            let at = |k: usize| if i >= k { data[i - k] } else { 0 };
            (at(1), at(2), (3..=10).rev().fold(0, |acc, k| acc << 8 | u64::from(at(k))))
        };
        let mut coder = fresh();
        let mut enc = Encoder::new(Vec::new());
        for (i, &b) in data.iter().enumerate() {
            coder.encode_mixed(&mut enc, u16::from(context(i).0), context(i), b, matched(i));
        }
        let out = enc.finish(0);
        let mut coder = fresh();
        let mut dec = Decoder::new(&out);
        for (i, &b) in data.iter().enumerate() {
            let got = coder.decode_mixed(&mut dec, u16::from(context(i).0), context(i), matched(i));
            assert_eq!(got, b, "byte {i}");
        }
        out.len()
    }

    #[test]
    fn order2_nodes_seeded_from_the_base_code_its_text_smaller() {
        let words = ["delta ", "decode ", "encode ", "base ", "copy ", "literal ", "model ", "seed "];
        let text = |seed: u64, len: usize| {
            let mut state = seed;
            let mut out = Vec::with_capacity(len);
            while out.len() < len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.extend_from_slice(words[(state % 8) as usize].as_bytes());
            }
            out
        };
        let base = text(3, 64 << 10);
        let data = text(11, 3000);
        let seeded = order2_size(&base, &data, true);
        let unseeded = order2_size(&base, &data, false);
        assert!(seeded * 20 < unseeded * 19, "{seeded} vs {unseeded}");
        // One pair followed by the same byte more often than its counts can hold.
        order2_size(&vec![0; 70 << 10], &data, true);
        // Context mixing (the `cm` feature) codes it smaller still.
        #[cfg(feature = "cm")]
        {
            let mixed = order2_size_with(&base, &data, true, true);
            assert!(mixed < seeded, "{mixed} vs {seeded}");
            order2_size_with(&vec![0; 70 << 10], &data, true, true);
        }
    }

    /// The table numbers contexts as a direct directory would: in first-visit order, the same
    /// number on every later visit, through each growth and the move into the directory, for
    /// both models' contexts; and never takes more memory than the directory.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn tables_number_contexts_in_first_visit_order() {
        for contexts in [256 * MIX_CLASSES, 1 << 16] {
            let mut tables = Tables::renew(Default::default(), contexts);
            let mut direct = vec![0u32; contexts];
            let mut next = 0;
            let mut x = 1u64;
            for i in 0..1_500_000usize {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                // Few contexts first, then all of them (and the first and last, the ends).
                let ctx = match i % 7 {
                    0 => 0,
                    1 => contexts - 1,
                    _ if i < 50_000 => (x % 300) as usize,
                    _ => (x % contexts as u64) as usize,
                };
                let (n, new) = tables.number(ctx);
                assert_eq!(new, direct[ctx] == 0, "{contexts} {i}");
                if new {
                    next += 1;
                    direct[ctx] = next;
                }
                assert_eq!(n + 1, direct[ctx] as usize, "{contexts} {i}");
                // Never more memory than the directory.
                assert!(tables.cells.len() * 8 < contexts * 4 || tables.cells.is_empty(), "{contexts} {i}");
            }
            assert_eq!(next as usize, contexts);
            assert!(tables.cells.is_empty() && tables.direct.len() == contexts);
        }
    }

    /// The seeds of every order-2 context against counts of the triples of the base sample's
    /// pieces (each piece's last two bytes start none; no more than `O1_WIDE_SAMPLE`).
    #[test]
    fn order2_seeds_count_the_triples_of_the_base_sample() {
        for len in [0, 1, 2, 3, 1000, 65_534, 65_535, 65_536, 65_537, 64 * 1024 + 63, 64 * 1100 + 37, 200_000] {
            let mut base = sample(len, len as u64 + 1);
            // Long runs of one pair too.
            for b in base.iter_mut().skip(len / 3).take(len / 5) {
                *b = 0x20;
            }
            let chunks = crate::codec::base_sample(&base, false, O2_SAMPLE_CHUNKS);
            let mut counts = vec![[0u16; 256]; 1 << 16];
            let mut budget = O1_WIDE_SAMPLE;
            for c in chunks.clone() {
                if budget == 0 {
                    break;
                }
                let n = c.len().saturating_sub(2).min(budget);
                budget -= n;
                for i in 0..n {
                    counts[usize::from(c[i]) << 8 | usize::from(c[i + 1])][usize::from(c[i + 2])] += 1;
                }
            }
            let mut coder = LitCoder::new();
            coder.mix_binary(true, false, 1 << 20);
            coder.seed_from(chunks, false, true);
            let Some(mut mix) = coder.mix.take() else {
                panic!("a mixed coder");
            };
            for (ctx, counts) in counts.iter().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                let (earlier, before) = ((ctx >> 8) as u8, ctx as u8);
                let t = mix.table_index(before, earlier, &coder.o1_next);
                let Some(seeds) = mix.seeds_of(t) else {
                    panic!("no seeds");
                };
                assert!(seeds.is_sorted(), "len {len} context {ctx:04x}");
                let mut seen = [0u16; 256];
                for &f in seeds {
                    seen[usize::from(f)] += 1;
                }
                assert_eq!(&seen, counts, "len {len} context {ctx:04x}");
            }
        }
    }

}
