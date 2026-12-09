//! Context mixing for the literals of level 6: the mixed model's order-1 tree and second tree
//! (for text the seeded order-2 one), an order-3 tree (hashed; for text seeded from the base
//! sample like order 2) and a word model, combined by a logistic mixer and refined by an
//! adaptive probability map, as in lpaq1 (M. Mahoney). Probabilities are of a zero bit, `PROB_BITS` wide, as in `rc`; all
//! arithmetic is in integers, so that encoder and decoder agree.

use crate::prelude::*;

use crate::rc::{PROB_BITS, Prob};

/// Points of the logistic function `4096 / (1 + e^-x)` at `x` = −16 … 16 (in 1/8 steps of the
/// stretched domain's 1/256 units, every 128).
pub(crate) const SQUASH_POINTS: [i32; 33] = [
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
/// The APM's cells: one context per tree node (the bits of the byte so far). Keyed also by
/// the byte before (65,536 contexts), few were met often enough to learn anything at its
/// rate: level 6 tuning text 0.16% larger in total (-0.27..-0.53% median per file for data
/// over 1 KB, -0.04..-0.15% for documents and source), fonts 0.17%, and each byte before's
/// block (16.9 KB) was zeroed when first used (small decodes: 7% more page faults).
const APM_CELLS: usize = 256 * APM_POINTS;
/// The APM's starting values: the probabilities at its points (×16).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)]
pub(crate) const APM_START: [u16; APM_POINTS] = {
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

/// Cells of a page of the tables (4 KiB) as a log, the unit [`Cm::encoding`] zeroes.
const DIRTY_LOG: u32 = 11;

/// Notes that the cells of the half-byte slot at `at` may be written ([`Cm::o3_dirty`]).
#[inline]
fn mark(dirty: &mut [u64], at: usize) -> usize {
    let page = at >> DIRTY_LOG;
    dirty[page >> 6] |= 1 << (page & 63);
    at
}

/// Finished encoder mixers kept for the next coding ([`Cm::give`]): two, as an encode's
/// trials hold at most a pricing and a coding model at once.
#[cfg(feature = "std")]
const SPARE_MAX: usize = 2;

#[cfg(feature = "std")]
std::thread_local! {
    static SPARE: core::cell::RefCell<Vec<Cm>> = const { core::cell::RefCell::new(Vec::new()) };
    /// Whether this thread's encode keeps finished mixers ([`keep_spare`]).
    static KEEP: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// While the returned scope lives, finished encoder mixers are kept for the next coding
/// ([`Cm::give`]) where `on`: an encode of text. Binary data gained nothing from them
/// (executables' level 6 encode 1.000) and held up to 35 MB more peak memory while the next coding
/// allocated (they code text-ordered literals too; consolidation C6). The outermost scope decides.
pub(crate) fn keep_spare(on: bool) -> KeepScope {
    #[cfg(feature = "std")]
    return KeepScope(on && !KEEP.replace(true));
    #[cfg(not(feature = "std"))]
    KeepScope({ let _ = on; false })
}

/// See [`keep_spare`].
pub(crate) struct KeepScope(bool);

impl Drop for KeepScope {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        if self.0 {
            KEEP.set(false);
        }
        #[cfg(not(feature = "std"))]
        let _ = self.0;
    }
}

/// The model's state besides the mixed model's two trees.
#[derive(Clone, Debug)]
pub(crate) struct Cm {
    o3_bits: u32,
    word_bits: u32,
    o3: Vec<Prob>,
    /// Decoder-only logical nibble-slot to packed-slot maps. An empty map keeps the
    /// encoder's direct indexing; zero in a map denotes an as-yet unused slot.
    o3_slots: Vec<u32>,
    word_slots: Vec<u32>,
    /// Encoder only: one bit per page of `o3` and `words` ([`DIRTY_LOG`] cells) whose cells may
    /// have been written, so that a mixer made in these tables zeroes only those ([`Cm::encoding`]).
    o3_dirty: Vec<u64>,
    word_dirty: Vec<u64>,
    /// Bit trees in the context of the word before (hashed): its letters and digits, lower
    /// case, up to ten bytes back; after another byte, the context of none.
    words: Vec<Prob>,
    weights: Vec<i32>,
    /// The APM's cells as offsets from `APM_START` (wrapping): zeroed memory is the start.
    apm: Vec<u16>,
    /// Current byte: start of its order-3 cells, and the sample's followers of its three
    /// bytes once looked up (and their cumulative counts when there are many).
    o3_context: u32,
    word_context: u32,
    /// Whether the order-3 context has no sample ([`Cm::begin`]): every lookup of its
    /// followers finds none.
    sampleless: bool,
    /// The current half byte's first cells in `o3` and `words`, and its key (the bits of the
    /// byte above the half byte; `u32::MAX` before the byte's first bit).
    o3_base: usize,
    word_base: usize,
    base_half: u32,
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
        Self::with_storage(len, false)
    }

    /// The same logical tables, with visited 16-cell slots stored in a dense prefix.
    /// Hash widths and collisions remain exactly those of `new`: they belong to the
    /// format. A slot has sixteen cells because the format hashes trees in nibbles.
    pub(crate) fn decoding(len: usize) -> Self {
        Self::with_storage(len, true)
    }

    #[allow(clippy::disallowed_methods)] // hash tables of at most 2^`O3_BITS` and 2^`WORD_BITS` cells, and constant ones
    fn with_storage(len: usize, packed: bool) -> Self {
        let bits = table_bits(len);
        // Reserve the full logical bound, without touching it. Slots append zeros only when
        // visited; reserving once avoids copying live cells on growth.
        let tables = if packed {
            (Vec::with_capacity(1 << bits.min(O3_BITS)), Vec::with_capacity(1 << bits.min(WORD_BITS)), vec![0; SETS * INPUTS], vec![0; APM_CELLS])
        } else {
            (vec![0; 1 << bits.min(O3_BITS)], vec![0; 1 << bits.min(WORD_BITS)], vec![0; SETS * INPUTS], vec![0; APM_CELLS])
        };
        Self::in_tables(bits, packed, tables)
    }

    /// A mixer as [`Cm::new`] makes it for `len` bytes, in the encoder tables of a finished
    /// one of the same size where this encode kept one ([`Cm::give`]): zeroed in place, not
    /// mapped and faulted in afresh (level 6 codes and prices with many models).
    pub(crate) fn encoding(len: usize) -> Box<Self> {
        #[cfg(feature = "std")]
        if crate::model::caching_samples() && KEEP.get() {
            let bits = table_bits(len);
            let fits = |c: &Self| c.o3_bits == bits.min(O3_BITS) && c.word_bits == bits.min(WORD_BITS);
            // A kept mixer of another size is dropped before the new one is made: tables kept
            // past their use were 10-36 MB more peak memory in containers (members of many sizes).
            let kept = SPARE.with_borrow_mut(|spare| {
                let k = spare.iter().position(fits);
                if k.is_none() {
                    spare.clear();
                }
                k.map(|k| spare.swap_remove(k))
            });
            if let Some(mut cm) = kept {
                // Only the pages its codings wrote: the others were never touched (a fresh table's
                // pages are mapped only when first written, and so are these).
                let zeroed = |mut v: Vec<Prob>, dirty: &[u64]| {
                    for (k, &bits) in dirty.iter().enumerate() {
                        let mut bits = bits;
                        while bits != 0 {
                            let page = k * 64 + bits.trailing_zeros() as usize;
                            v[page << DIRTY_LOG..(page + 1) << DIRTY_LOG].fill(0);
                            bits &= bits - 1;
                        }
                    }
                    v
                };
                let o3 = zeroed(core::mem::take(&mut cm.o3), &cm.o3_dirty);
                let words = zeroed(core::mem::take(&mut cm.words), &cm.word_dirty);
                let (mut weights, mut apm) = (core::mem::take(&mut cm.weights), core::mem::take(&mut cm.apm));
                weights.fill(0);
                apm.fill(0);
                return Box::new(Self::in_tables(bits, false, (o3, words, weights, apm)));
            }
        }
        Box::new(Self::new(len))
    }

    /// Keeps `cm`, a finished encoder mixer, for the next coding of this encode while it keeps
    /// its base sample's index ([`crate::model::cache_samples`]); else drops it.
    pub(crate) fn give(cm: Box<Self>) {
        #[cfg(feature = "std")]
        if crate::model::caching_samples() && KEEP.get() && cm.o3_slots.is_empty() {
            let left = SPARE.with_borrow_mut(|spare| {
                if spare.len() < SPARE_MAX {
                    #[allow(clippy::disallowed_methods)] // at most `SPARE_MAX`
                    spare.push(*cm);
                    None
                } else {
                    Some(cm)
                }
            });
            drop(left);
            return;
        }
        drop(cm);
    }

    /// Drops the kept mixers (the end of [`crate::model::cache_samples`]'s scope).
    #[cfg(feature = "std")]
    pub(crate) fn drop_spare() {
        SPARE.with_borrow_mut(Vec::clear);
    }

    /// The state [`Cm::new`] (or, `packed`, [`Cm::decoding`]) makes, for tables of `bits`, in
    /// `tables` (order 3, words, weights, APM), which hold zeros at their sizes (packed: empty
    /// trees).
    #[allow(clippy::disallowed_methods)] // hash tables of at most 2^`O3_BITS` and 2^`WORD_BITS` cells, and constant ones
    fn in_tables(bits: u32, packed: bool, (o3, words, mut weights, apm): (Vec<Prob>, Vec<Prob>, Vec<i32>, Vec<u16>)) -> Self {
        for set in weights.chunks_mut(INPUTS) {
            set[..3].fill(WEIGHT_START);
        }
        Self {
            o3,
            words,
            o3_slots: if packed { vec![0; 1 << (bits.min(O3_BITS) - 4)] } else { Vec::new() },
            word_slots: if packed { vec![0; 1 << (bits.min(WORD_BITS) - 4)] } else { Vec::new() },
            o3_dirty: if packed { Vec::new() } else { vec![0; (1usize << bits.min(O3_BITS) >> DIRTY_LOG).div_ceil(64)] },
            word_dirty: if packed { Vec::new() } else { vec![0; (1usize << bits.min(WORD_BITS) >> DIRTY_LOG).div_ceil(64)] },
            o3_bits: bits.min(O3_BITS),
            word_bits: bits.min(WORD_BITS),
            weights,
            apm,
            o3_context: 0,
            word_context: 0,
            sampleless: false,
            o3_base: 0,
            word_base: 0,
            base_half: u32::MAX,
            followers: Vec::new(),
            looked_up: false,
            cumulative: None,
            stretch: stretch_table(),
        }
    }

    /// Starts a byte after `before`, `earlier` and `older` (the bytes one and two back, and
    /// the eight before those, nearest lowest); `sampleless` where the order-3 context has no
    /// sample (binary data: no followers to look up).
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn begin(&mut self, (before, earlier, older): (u8, u8, u64), sampleless: bool) {
        self.sampleless = sampleless;
        let ctx = u32::from(before) | u32::from(earlier) << 8 | (older as u32 & 0xff) << 16;
        self.o3_context = ctx.wrapping_add(1).wrapping_mul(0x2545_f491);
        let history = [before, earlier].into_iter().chain((0..8).map(|k| (older >> (8 * k)) as u8));
        let word = history
            .take_while(|b| b.is_ascii_alphanumeric() || *b >= 0x80)
            .fold(0u32, |h, b| (h ^ u32::from(b.to_ascii_lowercase())).wrapping_mul(0x0100_0193));
        self.word_context = word.wrapping_add(0x9e37_79b9).wrapping_mul(0x2545_f491);
        self.looked_up = false;
        self.cumulative = None;
        self.base_half = u32::MAX;
    }

    /// Predicts the bit at tree cell `index` from the order-1 and order-2 probabilities;
    /// `followers` lists what followed the byte's order-3 context in the sample, looked up
    /// when an order-3 cell starts.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn predict<const DECODING: bool>(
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
        // A half byte's sixteen cells share one slot of each table: looked up at its first bit
        // (once per half byte and context, `begin` forgetting the last).
        if half as u32 != self.base_half {
            self.base_half = half as u32;
            let slot = (self.o3_context ^ half as u32).wrapping_mul(0x9e37_79b1) >> (32 - (self.o3_bits - 4));
            let o3_at = (slot as usize) << 4;
            self.o3_base = if DECODING { packed_at(&mut self.o3, &mut self.o3_slots, o3_at) } else { mark(&mut self.o3_dirty, o3_at) };
            let word_slot =
                (self.word_context ^ half as u32).wrapping_mul(0x9e37_79b1) >> (32 - (self.word_bits - 4));
            let word_at = (word_slot as usize) << 4;
            self.word_base = if DECODING { packed_at(&mut self.words, &mut self.word_slots, word_at) } else { mark(&mut self.word_dirty, word_at) };
        }
        let o3_at = self.o3_base | id;
        let mut o3 = self.o3[o3_at];
        // Without a sample (binary data) a new cell always starts from the order-2 probability:
        // what `seed` gives for no followers, chosen without a branch.
        if self.sampleless {
            let start = crate::rc::make_prob(p2 as u16, 0);
            o3 = if o3 == 0 { start } else { o3 };
        } else if o3 == 0 {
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
        let word_at = self.word_base | id;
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
        // Five scalar products: the sum is the same in any order (no overflow in i64).
        let dot = i64::from(st[0]) * i64::from(w[0])
            + i64::from(st[1]) * i64::from(w[1])
            + i64::from(st[2]) * i64::from(w[2])
            + i64::from(st[3]) * i64::from(w[3])
            + i64::from(st[4]) * i64::from(w[4]);
        let mixed = squash((dot >> 16).clamp(-2047, 2047) as i32);
        // The map interpolates between the two points around the mixed probability.
        let s = (stretch(t, mixed as u32) + 2048) * 32;
        let (lo, wt) = ((s >> 12) as usize, s & 0xfff);
        let row = node * APM_POINTS + lo;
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
    #[inline(always)]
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
        let st = &prediction.st;
        // Weights are 32-bit two's complement and wrap (FORMAT.md, context mixing): the format
        // must not depend on the build (debug builds panicked where release ones wrapped). The
        // steps are at most 2^12 (|st| < 2^11, |err| < 2^12, shifted by 11); no input known
        // reaches the wrap (2 MB of random data: |w| at most 439,469).
        w[0] = w[0].wrapping_add((st[0] * err) >> LEARNING_SHIFT);
        w[1] = w[1].wrapping_add((st[1] * err) >> LEARNING_SHIFT);
        w[2] = w[2].wrapping_add((st[2] * err) >> LEARNING_SHIFT);
        w[3] = w[3].wrapping_add((st[3] * err) >> LEARNING_SHIFT);
        w[4] = w[4].wrapping_add((st[4] * err) >> LEARNING_SHIFT);
        let target = (zero << 16) + (zero << APM_RATE) - zero - zero;
        let start = APM_START[prediction.apm_point];
        let cell = &mut self.apm[prediction.apm_at];
        let value = i32::from(cell.wrapping_add(start));
        *cell = ((value + ((target - value) >> APM_RATE)) as u16).wrapping_sub(start);
    }
}

/// Maps a logical slot without changing its sixteen cells or any hash collision.
/// Both maps and their packed tables are bounded by the original logical table.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn packed_at(probs: &mut Vec<Prob>, slots: &mut [u32], at: usize) -> usize {
    // Dense models also remain usable by the decoder (including model tests).
    if slots.is_empty() {
        return at;
    }
    let slot = &mut slots[at >> 4];
    if *slot == 0 {
        let start = probs.len();
        #[allow(clippy::disallowed_methods)] // 16 cells a slot touched: at most 2^22 cells
        probs.resize(start + 16, 0);
        // At most 2^22 cells: every physical offset fits in u32, including its sentinel.
        *slot = (start + 1) as u32;
    }
    (*slot as usize - 1) | (at & 15)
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
    fn packed_decoder_preserves_logical_cells() {
        // Exercise the format's smallest and largest hash widths, repeated slots,
        // hash collisions, matched nodes, and independent state after a clone.
        for len in [1, 2049, 131_073] {
            let mut dense = Cm::new(len);
            let mut packed = Cm::decoding(len);
            let mut random = 0x243f_6a88_85a3_08d3u64;
            for byte in 0..1024 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                #[allow(clippy::cast_possible_truncation)]
                let ctx = (random as u8, (random >> 8) as u8, random.rotate_left(16));
                dense.begin(ctx, false);
                packed.begin(ctx, false);
                let mut node = 1;
                for bit in 0..8 {
                    let index = if byte % 3 == 0 { 0x100 + ((byte & 1) << 8) + node } else { node };
                    let followers = |out: &mut Vec<u8>| out.extend_from_slice(b"some sample followers, some repeated");
                    let a = dense.predict::<false>(2048, 1536, index, followers);
                    let b = packed.predict::<true>(2048, 1536, index, followers);
                    assert_eq!(a.p, b.p, "len={len}, byte={byte}, bit={bit}");
                    let one = (random >> bit) & 1 != 0;
                    dense.update(&a, one);
                    packed.update(&b, one);
                    node = (node << 1) | usize::from(one);
                }
                if byte == 511 {
                    packed = packed.clone();
                }
            }
            for (dense, values, slots) in [
                (&dense.o3, &packed.o3, &packed.o3_slots),
                (&dense.words, &packed.words, &packed.word_slots),
            ] {
                for (logical, &slot) in slots.iter().enumerate().filter(|(_, slot)| **slot != 0) {
                    let start = slot as usize - 1;
                    assert_eq!(&dense[logical * 16..logical * 16 + 16], &values[start..start + 16]);
                }
                assert!(values.len() <= dense.len());
            }
        }
    }

    /// A mixer made in the tables of a finished one (inside an encode's sample scope) has the
    /// state of a new one, also after the finished one was used; outside the scope none is kept.
    #[cfg(feature = "std")]
    #[test]
    fn mixers_made_in_kept_tables_are_new() {
        let fresh = |len| alloc::format!("{:?}", Cm::new(len));
        let scope = crate::model::cache_samples(true);
        let keep = keep_spare(true);
        for len in [1, 2049, 131_073, 2049] {
            let mut cm = Cm::encoding(len);
            assert_eq!(alloc::format!("{cm:?}"), fresh(len), "len={len}");
            let mut random = 0x243f_6a88_85a3_08d3u64;
            for byte in 0..256 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                #[allow(clippy::cast_possible_truncation)]
                cm.begin((random as u8, (random >> 8) as u8, random.rotate_left(16)), byte % 5 == 0);
                let mut node = 1;
                for bit in 0..8 {
                    let p = cm.predict::<false>(2048, 1536, node, |out: &mut Vec<u8>| out.extend_from_slice(b"followers"));
                    let one = (random >> bit) & 1 != 0;
                    cm.update(&p, one);
                    node = (node << 1) | usize::from(one);
                }
            }
            Cm::give(cm);
        }
        assert!(SPARE.with_borrow(|s| !s.is_empty()));
        drop(scope);
        drop(keep);
        assert!(SPARE.with_borrow(Vec::is_empty));
        Cm::give(Cm::encoding(2049));
        assert!(SPARE.with_borrow(Vec::is_empty));
    }

    #[test]
    fn stretch_inverts_squash() {
        for x in (-1200..1200).step_by(37) {
            let p = squash(x).cast_unsigned();
            assert!((stretch(stretch_table(), p) - x).abs() <= 40, "{x} {p}");
        }
        assert!(squash(0) == 2047 && stretch(stretch_table(), 2047) == 0);
    }
}
