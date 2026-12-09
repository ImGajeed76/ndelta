//! LZMA2 encoding as liblzma does it: the same symbols, prices, parsing and chunks.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::lzma::{
    ALIGN_BITS, ALIGN_SIZE, DIST_SLOTS, DIST_STATES, END_POS_MODEL_INDEX, FULL_DISTANCES, LEN_HIGH_SYMBOLS,
    LEN_LOW_SYMBOLS, LEN_MID_SYMBOLS, LenProbs, MATCH_LEN_MAX, MATCH_LEN_MIN, POS_STATES_MAX, Probs, Props,
    START_POS_MODEL_INDEX, State, len_to_pos_state,
};
use crate::mf::{Kind, Match, MatchFinder};
use crate::rc::{
    INFINITY_PRICE, RangeEncoder, bit_0_price, bit_1_price, bit_price, bittree_price, direct_price, reverse_price,
};

/// Positions the normal parser looks ahead at most.
const OPTS: usize = 1 << 12;
/// Room the encoder leaves in a chunk for one more step (liblzma's `LOOP_INPUT_MAX`).
const LOOP_INPUT_MAX: usize = OPTS + 1;
const REPS: u32 = 4;
const LEN_SYMBOLS: usize = (LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS + LEN_HIGH_SYMBOLS) as usize;
pub(crate) const CHUNK_MAX: usize = 1 << 16;
const UNCOMPRESSED_MAX: usize = 1 << 21;

/// The encoder settings of a preset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Options {
    pub(crate) props: Props,
    pub(crate) dict_size: u32,
    pub(crate) fast: bool,
    pub(crate) mf: Kind,
    pub(crate) nice_len: u32,
    pub(crate) depth: u32,
}

impl Options {
    /// The xz tools' preset `level` (0–9), extreme or not.
    pub(crate) fn preset(level: u8, extreme: bool) -> Self {
        const DICT_POW2: [u32; 10] = [18, 20, 21, 22, 22, 23, 23, 24, 25, 26];
        let level = level.min(9);
        let mut o = if level <= 3 {
            Self {
                props: Props { lc: 3, lp: 0, pb: 2 },
                dict_size: 1 << DICT_POW2[usize::from(level)],
                fast: true,
                mf: if level == 0 { Kind::Hc3 } else { Kind::Hc4 },
                nice_len: if level <= 1 { 128 } else { 273 },
                depth: [4, 8, 24, 48][usize::from(level)],
            }
        } else {
            Self {
                props: Props { lc: 3, lp: 0, pb: 2 },
                dict_size: 1 << DICT_POW2[usize::from(level)],
                fast: false,
                mf: Kind::Bt4,
                nice_len: match level {
                    4 => 16,
                    5 => 32,
                    _ => 64,
                },
                depth: 0,
            }
        };
        if extreme {
            o.fast = false;
            o.mf = Kind::Bt4;
            if level == 3 || level == 5 {
                o.nice_len = 192;
                o.depth = 0;
            } else {
                o.nice_len = 273;
                o.depth = 512;
            }
        }
        o
    }

    /// The LZMA2 dictionary size byte.
    pub(crate) fn dict_byte(self) -> u8 {
        let mut d = self.dict_size.max(4096) - 1;
        d |= d >> 2;
        d |= d >> 3;
        d |= d >> 4;
        d |= d >> 8;
        d |= d >> 16;
        if d == u32::MAX { 40 } else { (dist_slot(d + 1) - 24) as u8 }
    }
}

/// The distance slot of `dist`.
#[inline(always)]
pub(crate) fn dist_slot(dist: u32) -> u32 {
    if dist <= 4 {
        dist
    } else {
        let i = dist.ilog2();
        i + i + ((dist >> (i - 1)) & 1)
    }
}

/// Prices of a length coder, kept current for the normal parser.
#[cfg_attr(test, derive(PartialEq))]
struct LenPrices {
    /// Per position state (a fixed number of them: indexes masked to it need no checks).
    prices: Box<[[u32; LEN_SYMBOLS]; POS_STATES_MAX]>,
    table_size: u32,
    counters: [u32; POS_STATES_MAX],
}

impl LenPrices {
    #[allow(clippy::disallowed_methods)] // fixed: price tables
    fn new(table_size: u32) -> Self {
        let Ok(prices) = vec![[0; LEN_SYMBOLS]; POS_STATES_MAX].into_boxed_slice().try_into() else {
            unreachable!()
        };
        Self { prices, table_size, counters: [0; POS_STATES_MAX] }
    }

    fn update(&mut self, probs: &LenProbs, pos_state: usize) {
        let table_size = self.table_size;
        self.counters[pos_state] = table_size;
        let a0 = bit_0_price(probs.choice);
        let a1 = bit_1_price(probs.choice);
        let b0 = a1 + bit_0_price(probs.choice2);
        let b1 = a1 + bit_1_price(probs.choice2);
        let prices = &mut self.prices[pos_state];
        let mut i = 0;
        while i < table_size && i < LEN_LOW_SYMBOLS {
            prices[i as usize] = a0 + bittree_price(&probs.low[pos_state], 3, i);
            i += 1;
        }
        while i < table_size && i < LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS {
            prices[i as usize] = b0 + bittree_price(&probs.mid[pos_state], 3, i - LEN_LOW_SYMBOLS);
            i += 1;
        }
        while i < table_size {
            prices[i as usize] = b1 + bittree_price(&probs.high, 8, i - LEN_LOW_SYMBOLS - LEN_MID_SYMBOLS);
            i += 1;
        }
    }

    #[inline(always)]
    fn price(&self, len: u32, pos_state: usize) -> u32 {
        self.prices[pos_state][(len - MATCH_LEN_MIN) as usize]
    }
}

/// One position of the normal parser.
#[derive(Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq))]
struct Optimal {
    state: State,
    prev_1_is_literal: bool,
    prev_2: bool,
    pos_prev_2: u32,
    back_prev_2: u32,
    price: u32,
    pos_prev: u32,
    back_prev: u32,
    backs: [u32; 4],
}

impl Optimal {
    fn make_literal(&mut self) {
        self.back_prev = u32::MAX;
        self.prev_1_is_literal = false;
    }

    fn make_short_rep(&mut self) {
        self.back_prev = 0;
        self.prev_1_is_literal = false;
    }

    fn is_short_rep(&self) -> bool {
        self.back_prev == 0
    }
}

/// The prices of fresh probabilities, alike after every reset (the normal parser's): those of a
/// length (alike in every position state and in both length coders) and of distances.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(PartialEq))]
struct FreshPrices {
    len: [u32; LEN_SYMBOLS],
    dist_slot: [[u32; DIST_SLOTS]; DIST_STATES],
    dist: [[u32; FULL_DISTANCES as usize]; DIST_STATES],
    align: [u32; ALIGN_SIZE as usize],
}

/// The LZMA encoder of one block.
pub(crate) struct Encoder<'a> {
    pub(crate) rc: RangeEncoder,
    pub(crate) mf: MatchFinder<'a>,
    opts_cfg: Options,
    uncomp_size: u64,
    state: State,
    reps: [u32; 4],
    matches: Vec<Match>,
    matches_count: u32,
    longest_match_length: u32,
    initialized: bool,
    /// Position states are taken modulo `POS_STATES_MAX` as well (they are below it), so
    /// indexing the tables by them needs no bounds checks.
    pos_mask: u32,
    literal_mask: u32,
    probs: Box<Probs>,
    match_len: LenPrices,
    rep_len: LenPrices,
    dist_slot_prices: [[u32; DIST_SLOTS]; DIST_STATES],
    dist_prices: [[u32; FULL_DISTANCES as usize]; DIST_STATES],
    dist_table_size: u32,
    match_price_count: u32,
    align_prices: [u32; ALIGN_SIZE as usize],
    align_price_count: u32,
    opts_end_index: u32,
    opts_current_index: u32,
    /// Indexed modulo its length, so without bounds checks (every index is below it; the
    /// checks were 1.5 KB of the decoder, which rebuilds xz streams).
    opts: Box<[Optimal; OPTS]>,
    /// Computed once for the encoder and copied at each reset (C12: each block's reset and first
    /// step computed them again, the most of a block of a few bytes once its tables were kept).
    fresh: FreshPrices,
}

impl<'a> Encoder<'a> {
    #[allow(clippy::disallowed_methods)] // fixed: price tables and one position's matches
    pub(crate) fn new(data: &'a [u8], o: Options) -> Self {
        let mf = MatchFinder::new(data, o.mf, o.dict_size, o.nice_len, o.depth);
        let nice_len = o.nice_len.max(o.mf.hash_bytes());
        let mut log_size = 0;
        while (1u64 << log_size) < u64::from(o.dict_size) {
            log_size += 1;
        }
        let table_size = nice_len + 1 - MATCH_LEN_MIN;
        let mut e = Self {
            rc: RangeEncoder::new(),
            mf,
            opts_cfg: o,
            uncomp_size: 0,
            state: State::default(),
            reps: [0; 4],
            matches: Vec::with_capacity(MATCH_LEN_MAX as usize + 1),
            matches_count: 0,
            longest_match_length: 0,
            initialized: false,
            pos_mask: (1 << o.props.pb) - 1,
            literal_mask: (0x100 << o.props.lp) - (0x100 >> o.props.lc),
            probs: Probs::new(o.props),
            match_len: LenPrices::new(table_size),
            rep_len: LenPrices::new(table_size),
            dist_slot_prices: [[0; DIST_SLOTS]; DIST_STATES],
            dist_prices: [[0; FULL_DISTANCES as usize]; DIST_STATES],
            dist_table_size: log_size * 2,
            match_price_count: 0,
            align_prices: [0; ALIGN_SIZE as usize],
            align_price_count: 0,
            opts_end_index: 0,
            opts_current_index: 0,
            opts: match vec![Optimal::default(); OPTS].into_boxed_slice().try_into() {
                Ok(opts) => opts,
                Err(_) => unreachable!(),
            },
            fresh: FreshPrices {
                len: [0; LEN_SYMBOLS],
                dist_slot: [[0; DIST_SLOTS]; DIST_STATES],
                dist: [[0; FULL_DISTANCES as usize]; DIST_STATES],
                align: [0; ALIGN_SIZE as usize],
            },
        };
        if !o.fast {
            // The probabilities are fresh: the prices a reset starts from.
            e.match_len.update(&e.probs.match_len, 0);
            e.fresh.len = e.match_len.prices[0];
            dist_prices(&e.probs, e.dist_table_size, &mut e.fresh.dist_slot, &mut e.fresh.dist);
            align_prices(&e.probs, &mut e.fresh.align);
        }
        #[cfg(test)]
        crate::mf::setup::add(OPTS);
        e.reset();
        e
    }

    /// Takes `data`, the next block of a stream with the same options: the encoder
    /// [`Encoder::new`] makes for it, from the tables of the last block (C12: their setup took
    /// seconds for a stream of tiny blocks, whatever their size). The parser's steps are reset
    /// as far as the last block can have written them: the normal parser writes steps at
    /// offsets from a position to the end of the block at most (`buf_avail_full`).
    pub(crate) fn next_block(&mut self, data: &'a [u8]) {
        let written = (self.mf.data.len() + 1).min(OPTS);
        self.mf.next_block(data, self.opts_cfg.dict_size);
        self.rc = RangeEncoder::new();
        self.uncomp_size = 0;
        self.matches.clear();
        self.matches_count = 0;
        self.longest_match_length = 0;
        self.initialized = false;
        // The distance prices are left as they are: the reset copies the fresh ones in (the
        // fast parser never writes them: zero, as in a new encoder).
        self.opts[..written].fill(Optimal::default());
        #[cfg(test)]
        crate::mf::setup::add(written);
        self.reset();
    }

    /// Tests: whether this encoder is in the state `other` is in, every table alike, its match
    /// finder's tables all empty.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.rc == other.rc
            && self.mf.same_and_empty(&other.mf)
            && self.opts_cfg == other.opts_cfg
            && (self.uncomp_size, self.state, self.reps) == (other.uncomp_size, other.state, other.reps)
            && (self.matches.len(), self.matches.capacity()) == (other.matches.len(), other.matches.capacity())
            && (self.matches_count, self.longest_match_length, self.initialized) == (other.matches_count, other.longest_match_length, other.initialized)
            && (self.pos_mask, self.literal_mask) == (other.pos_mask, other.literal_mask)
            && self.probs == other.probs
            && (self.match_len == other.match_len && self.rep_len == other.rep_len)
            && (self.dist_slot_prices == other.dist_slot_prices && self.dist_prices == other.dist_prices)
            && (self.dist_table_size, self.match_price_count) == (other.dist_table_size, other.match_price_count)
            && (self.align_prices == other.align_prices && self.align_price_count == other.align_price_count)
            && (self.opts_end_index, self.opts_current_index) == (other.opts_end_index, other.opts_current_index)
            && self.opts == other.opts
            && self.fresh == other.fresh
    }

    /// liblzma's `lzma_lzma_encoder_reset`: probabilities, state and prices start over.
    pub(crate) fn reset(&mut self) {
        self.state = State::default();
        self.reps = [0; 4];
        self.probs = Probs::new(self.opts_cfg.props);
        if self.opts_cfg.fast {
            self.match_price_count = u32::MAX / 2;
            self.align_price_count = u32::MAX / 2;
        } else {
            // The prices of the fresh probabilities: those `update` gives each position state of
            // both length coders, and those the parser's first step computed (no symbol is coded
            // before it, and nothing is searched ahead after a reset: C12, the same values).
            debug_assert_eq!(self.mf.read_ahead, 0);
            for pos_state in 0..=self.pos_mask as usize {
                for prices in [&mut self.match_len, &mut self.rep_len] {
                    prices.prices[pos_state] = self.fresh.len;
                    prices.counters[pos_state] = prices.table_size;
                }
            }
            self.dist_slot_prices = self.fresh.dist_slot;
            self.dist_prices = self.fresh.dist;
            self.align_prices = self.fresh.align;
            self.match_price_count = 0;
            self.align_price_count = 0;
            #[cfg(test)]
            crate::mf::setup::add(2 * (self.pos_mask as usize + 1) * LEN_SYMBOLS + size_of::<FreshPrices>() / 4 - LEN_SYMBOLS);
        }
        self.opts_end_index = 0;
        self.opts_current_index = 0;
    }

    /// Positions found but not coded, plus those not yet searched.
    pub(crate) fn unencoded(&self) -> usize {
        self.mf.data.len() - self.mf.read_pos + self.mf.read_ahead as usize
    }

    /// The position of the next symbol.
    pub(crate) fn position(&self) -> usize {
        self.mf.read_pos - self.mf.read_ahead as usize
    }

    #[inline(always)]
    fn literal_base(&self, pos: u32, prev: u8) -> usize {
        3 * (((((pos << 8) + u32::from(prev)) & self.literal_mask) << self.opts_cfg.props.lc) as usize)
    }

    /// Codes symbols until the chunk is full (`limit`: its last position) or the input is
    /// used up, then flushes the range coder (liblzma's `lzma_lzma_encode`).
    pub(crate) fn encode_chunk(&mut self, limit: usize) {
        if !self.initialized {
            if !self.mf.data.is_empty() {
                self.mf.skip(1);
                self.mf.read_ahead = 0;
                self.rc.bit(&mut self.probs.is_match[0][0], 0);
                let first = u32::from(self.mf.data[0]);
                self.rc.bittree(&mut self.probs.literal[..0x300], 8, first);
                self.uncomp_size += 1;
            }
            self.initialized = true;
        }
        loop {
            if self.position() >= limit
                || self.rc.out.len() as u64 + self.rc.pending() >= (CHUNK_MAX - LOOP_INPUT_MAX) as u64
            {
                break;
            }
            if self.mf.read_pos >= self.mf.data.len() && self.mf.read_ahead == 0 {
                break;
            }
            let position = self.uncomp_size as u32;
            let (back, len) = if self.opts_cfg.fast { self.optimum_fast() } else { self.optimum_normal(position) };
            self.encode_symbol(back, len, position);
            self.uncomp_size += u64::from(len);
        }
        self.rc.flush();
    }

    fn encode_symbol(&mut self, back: u32, len: u32, position: u32) {
        let pos_state = (position & self.pos_mask) as usize % POS_STATES_MAX;
        let s = self.state.index();
        if back == u32::MAX {
            self.rc.bit(&mut self.probs.is_match[s][pos_state], 0);
            let at = self.position();
            let cur = u32::from(self.mf.data[at]);
            let base = self.literal_base(position, self.mf.data[at - 1]);
            if self.state.is_literal() {
                self.state.update_literal();
                self.rc.bittree(&mut self.probs.literal[base..base + 0x300], 8, cur);
            } else {
                self.state.update_literal();
                let match_byte = u32::from(self.mf.data[at - self.reps[0] as usize - 1]);
                literal_matched(&mut self.rc, &mut self.probs.literal[base..base + 0x300], match_byte, cur);
            }
        } else {
            self.rc.bit(&mut self.probs.is_match[s][pos_state], 1);
            if back < REPS {
                self.rc.bit(&mut self.probs.is_rep[s], 1);
                self.rep_match(pos_state, back, len);
            } else {
                self.rc.bit(&mut self.probs.is_rep[s], 0);
                self.encode_match(pos_state, back - REPS, len);
            }
        }
        self.mf.read_ahead -= len;
    }

    fn length(&mut self, rep: bool, pos_state: usize, len: u32) {
        // liblzma queues a symbol's bits and applies them after the symbol: prices refreshed
        // here see the probabilities from before this length.
        if !self.opts_cfg.fast {
            let prices = if rep { &mut self.rep_len } else { &mut self.match_len };
            prices.counters[pos_state] -= 1;
            if prices.counters[pos_state] == 0 {
                let probs = if rep { &self.probs.rep_len } else { &self.probs.match_len };
                prices.update(probs, pos_state);
            }
        }
        let probs = if rep { &mut self.probs.rep_len } else { &mut self.probs.match_len };
        let l = len - MATCH_LEN_MIN;
        if l < LEN_LOW_SYMBOLS {
            self.rc.bit(&mut probs.choice, 0);
            self.rc.bittree(&mut probs.low[pos_state], 3, l);
        } else {
            self.rc.bit(&mut probs.choice, 1);
            let l = l - LEN_LOW_SYMBOLS;
            if l < LEN_MID_SYMBOLS {
                self.rc.bit(&mut probs.choice2, 0);
                self.rc.bittree(&mut probs.mid[pos_state], 3, l);
            } else {
                self.rc.bit(&mut probs.choice2, 1);
                self.rc.bittree(&mut probs.high, 8, l - LEN_MID_SYMBOLS);
            }
        }
    }

    fn encode_match(&mut self, pos_state: usize, distance: u32, len: u32) {
        self.state.update_match();
        self.length(false, pos_state, len);
        let slot = dist_slot(distance);
        let dist_state = len_to_pos_state(len);
        self.rc.bittree(&mut self.probs.pos_slot[dist_state], 6, slot);
        if slot >= START_POS_MODEL_INDEX {
            let footer_bits = (slot >> 1) - 1;
            let base = (2 | (slot & 1)) << footer_bits;
            let reduced = distance - base;
            if slot < END_POS_MODEL_INDEX {
                let at = (base - slot) as usize;
                self.rc.reverse(&mut self.probs.pos_special[at..], footer_bits, reduced);
            } else {
                self.rc.direct(reduced >> ALIGN_BITS, footer_bits - ALIGN_BITS);
                self.rc.reverse(&mut self.probs.pos_align, ALIGN_BITS, reduced & (ALIGN_SIZE - 1));
                self.align_price_count += 1;
            }
        }
        self.reps = [distance, self.reps[0], self.reps[1], self.reps[2]];
        self.match_price_count += 1;
    }

    fn rep_match(&mut self, pos_state: usize, rep: u32, len: u32) {
        let s = self.state.index();
        if rep == 0 {
            self.rc.bit(&mut self.probs.is_rep0[s], 0);
            self.rc.bit(&mut self.probs.is_rep0_long[s][pos_state], u32::from(len != 1));
        } else {
            let distance = self.reps[rep as usize];
            self.rc.bit(&mut self.probs.is_rep0[s], 1);
            if rep == 1 {
                self.rc.bit(&mut self.probs.is_rep1[s], 0);
            } else {
                self.rc.bit(&mut self.probs.is_rep1[s], 1);
                self.rc.bit(&mut self.probs.is_rep2[s], rep - 2);
                if rep == 3 {
                    self.reps[3] = self.reps[2];
                }
                self.reps[2] = self.reps[1];
            }
            self.reps[1] = self.reps[0];
            self.reps[0] = distance;
        }
        if len == 1 {
            self.state.update_short_rep();
        } else {
            self.length(true, pos_state, len);
            self.state.update_long_rep();
        }
    }

    // ---- The fast parser (presets 0–3). ----

    /// Whether the first two bytes at `a` and `b` differ.
    #[inline(always)]
    fn not_equal_16(&self, a: usize, b: usize) -> bool {
        self.mf.byte(a) != self.mf.byte(b) || self.mf.byte(a + 1) != self.mf.byte(b + 1)
    }

    fn find_matches(&mut self) -> (u32, u32) {
        let mut matches = core::mem::take(&mut self.matches);
        let len = self.mf.find(&mut matches);
        let count = matches.len() as u32;
        self.matches = matches;
        (len, count)
    }

    #[allow(clippy::too_many_lines)]
    fn optimum_fast(&mut self) -> (u32, u32) {
        let nice_len = self.mf.nice_len;
        let (mut len_main, mut matches_count) = if self.mf.read_ahead == 0 {
            self.find_matches()
        } else {
            (self.longest_match_length, self.matches_count)
        };
        let buf = self.mf.read_pos - 1;
        let buf_avail = (self.mf.avail() + 1).min(MATCH_LEN_MAX as usize) as u32;
        if buf_avail < 2 {
            return (u32::MAX, 1);
        }
        let mut rep_len = 0;
        let mut rep_index = 0;
        for i in 0..REPS {
            let back = buf - self.reps[i as usize] as usize - 1;
            if self.not_equal_16(buf, back) {
                continue;
            }
            let len = self.mf.common(buf, back, 2, buf_avail);
            if len >= nice_len {
                self.mf.skip(len - 1);
                return (i, len);
            }
            if len > rep_len {
                rep_index = i;
                rep_len = len;
            }
        }
        if len_main >= nice_len {
            let back = self.matches[matches_count as usize - 1].dist + REPS;
            self.mf.skip(len_main - 1);
            return (back, len_main);
        }
        let change_pair = |small: u32, big: u32| (big >> 7) > small;
        let mut back_main = 0;
        if len_main >= 2 {
            back_main = self.matches[matches_count as usize - 1].dist;
            while matches_count > 1 && len_main == self.matches[matches_count as usize - 2].len + 1 {
                if !change_pair(self.matches[matches_count as usize - 2].dist, back_main) {
                    break;
                }
                matches_count -= 1;
                len_main = self.matches[matches_count as usize - 1].len;
                back_main = self.matches[matches_count as usize - 1].dist;
            }
            if len_main == 2 && back_main >= 0x80 {
                len_main = 1;
            }
        }
        if rep_len >= 2
            && (rep_len + 1 >= len_main
                || (rep_len + 2 >= len_main && back_main > 1 << 9)
                || (rep_len + 3 >= len_main && back_main > 1 << 15))
        {
            self.mf.skip(rep_len - 1);
            return (rep_index, rep_len);
        }
        if len_main < 2 || buf_avail <= 2 {
            return (u32::MAX, 1);
        }
        let (longest, count) = self.find_matches();
        self.longest_match_length = longest;
        self.matches_count = count;
        if longest >= 2 {
            let new_dist = self.matches[count as usize - 1].dist;
            if (longest >= len_main && new_dist < back_main)
                || (longest == len_main + 1 && !change_pair(back_main, new_dist))
                || longest > len_main + 1
                || (longest + 1 >= len_main && len_main >= 3 && change_pair(new_dist, back_main))
            {
                return (u32::MAX, 1);
            }
        }
        let buf = buf + 1;
        let limit = 2.max(len_main - 1);
        for i in 0..REPS {
            let back = buf - self.reps[i as usize] as usize - 1;
            if self.mf.common(buf, back, 0, limit) == limit {
                return (u32::MAX, 1);
            }
        }
        self.mf.skip(len_main - 2);
        (back_main + REPS, len_main)
    }

    // ---- The normal parser (presets 4–9, extreme). ----

    fn literal_price(&self, pos: u32, prev: u8, match_mode: bool, match_byte: u8, symbol: u8) -> u32 {
        let base = self.literal_base(pos, prev);
        let probs = &self.probs.literal[base..base + 0x300];
        if !match_mode {
            return bittree_price(probs, 8, u32::from(symbol));
        }
        let mut price = 0;
        let mut offset = 0x100u32;
        let mut symbol = u32::from(symbol) + (1 << 8);
        let mut match_byte = u32::from(match_byte);
        loop {
            match_byte <<= 1;
            let match_bit = match_byte & offset;
            let index = offset + match_bit + (symbol >> 8);
            let bit = (symbol >> 7) & 1;
            price += bit_price(probs[index as usize], bit);
            symbol <<= 1;
            offset &= !(match_byte ^ symbol);
            if symbol >= 1 << 16 {
                break;
            }
        }
        price
    }

    fn short_rep_price(&self, state: State, pos_state: usize) -> u32 {
        bit_0_price(self.probs.is_rep0[state.index()]) + bit_0_price(self.probs.is_rep0_long[state.index()][pos_state])
    }

    fn pure_rep_price(&self, rep_index: u32, state: State, pos_state: usize) -> u32 {
        let s = state.index();
        if rep_index == 0 {
            bit_0_price(self.probs.is_rep0[s]) + bit_1_price(self.probs.is_rep0_long[s][pos_state])
        } else {
            let mut price = bit_1_price(self.probs.is_rep0[s]);
            if rep_index == 1 {
                price += bit_0_price(self.probs.is_rep1[s]);
            } else {
                price += bit_1_price(self.probs.is_rep1[s]);
                price += bit_price(self.probs.is_rep2[s], rep_index - 2);
            }
            price
        }
    }

    fn rep_price(&self, rep_index: u32, len: u32, state: State, pos_state: usize) -> u32 {
        self.rep_len.price(len, pos_state) + self.pure_rep_price(rep_index, state, pos_state)
    }

    fn dist_len_price(&self, dist: u32, len: u32, pos_state: usize) -> u32 {
        let dist_state = len_to_pos_state(len);
        let price = if dist < FULL_DISTANCES {
            self.dist_prices[dist_state][dist as usize]
        } else {
            self.dist_slot_prices[dist_state][dist_slot(dist) as usize]
                + self.align_prices[(dist & (ALIGN_SIZE - 1)) as usize]
        };
        price + self.match_len.price(len, pos_state)
    }

    fn fill_dist_prices(&mut self) {
        dist_prices(&self.probs, self.dist_table_size, &mut self.dist_slot_prices, &mut self.dist_prices);
        self.match_price_count = 0;
    }

    fn fill_align_prices(&mut self) {
        align_prices(&self.probs, &mut self.align_prices);
        self.align_price_count = 0;
    }

    fn backward(&mut self, mut cur: u32) -> (u32, u32) {
        self.opts_end_index = cur;
        let mut pos_mem = self.opts[cur as usize % OPTS].pos_prev;
        let mut back_mem = self.opts[cur as usize % OPTS].back_prev;
        loop {
            if self.opts[cur as usize % OPTS].prev_1_is_literal {
                self.opts[pos_mem as usize % OPTS].make_literal();
                self.opts[pos_mem as usize % OPTS].pos_prev = pos_mem - 1;
                if self.opts[cur as usize % OPTS].prev_2 {
                    let (pos_prev_2, back_prev_2) =
                        (self.opts[cur as usize % OPTS].pos_prev_2, self.opts[cur as usize % OPTS].back_prev_2);
                    let o = &mut self.opts[(pos_mem as usize - 1) % OPTS];
                    o.prev_1_is_literal = false;
                    o.pos_prev = pos_prev_2;
                    o.back_prev = back_prev_2;
                }
            }
            let pos_prev = pos_mem;
            let back_cur = back_mem;
            back_mem = self.opts[pos_prev as usize % OPTS].back_prev;
            pos_mem = self.opts[pos_prev as usize % OPTS].pos_prev;
            self.opts[pos_prev as usize % OPTS].back_prev = back_cur;
            self.opts[pos_prev as usize % OPTS].pos_prev = cur;
            cur = pos_prev;
            if cur == 0 {
                break;
            }
        }
        self.opts_current_index = self.opts[0].pos_prev;
        (self.opts[0].back_prev, self.opts[0].pos_prev)
    }

    /// The first step of the normal parser; `None` with a decision made, else `len_end`.
    #[allow(clippy::too_many_lines)]
    fn helper1(&mut self, position: u32) -> Result<u32, (u32, u32)> {
        let nice_len = self.mf.nice_len;
        let (len_main, matches_count) = if self.mf.read_ahead == 0 {
            self.find_matches()
        } else {
            (self.longest_match_length, self.matches_count)
        };
        let buf_avail = (self.mf.avail() + 1).min(MATCH_LEN_MAX as usize) as u32;
        if buf_avail < 2 {
            return Err((u32::MAX, 1));
        }
        let buf = self.mf.read_pos - 1;
        let mut rep_lens = [0u32; 4];
        let mut rep_max_index = 0;
        for i in 0..REPS as usize {
            let back = buf - self.reps[i] as usize - 1;
            if self.not_equal_16(buf, back) {
                rep_lens[i] = 0;
                continue;
            }
            rep_lens[i] = self.mf.common(buf, back, 2, buf_avail);
            if rep_lens[i] > rep_lens[rep_max_index] {
                rep_max_index = i;
            }
        }
        if rep_lens[rep_max_index] >= nice_len {
            let len = rep_lens[rep_max_index];
            self.mf.skip(len - 1);
            return Err((rep_max_index as u32, len));
        }
        if len_main >= nice_len {
            let back = self.matches[matches_count as usize - 1].dist + REPS;
            self.mf.skip(len_main - 1);
            return Err((back, len_main));
        }
        let current_byte = self.mf.byte(buf);
        let match_byte = self.mf.byte(buf - self.reps[0] as usize - 1);
        if len_main < 2 && current_byte != match_byte && rep_lens[rep_max_index] < 2 {
            return Err((u32::MAX, 1));
        }
        self.opts[0].state = self.state;
        let pos_state = (position & self.pos_mask) as usize % POS_STATES_MAX;
        let s = self.state.index();
        self.opts[1].price = bit_0_price(self.probs.is_match[s][pos_state])
            + self.literal_price(position, self.mf.byte(buf - 1), !self.state.is_literal(), match_byte, current_byte);
        self.opts[1].make_literal();
        let match_price = bit_1_price(self.probs.is_match[s][pos_state]);
        let rep_match_price = match_price + bit_1_price(self.probs.is_rep[s]);
        if match_byte == current_byte {
            let short_rep_price = rep_match_price + self.short_rep_price(self.state, pos_state);
            if short_rep_price < self.opts[1].price {
                self.opts[1].price = short_rep_price;
                self.opts[1].make_short_rep();
            }
        }
        let len_end = len_main.max(rep_lens[rep_max_index]);
        if len_end < 2 {
            return Err((self.opts[1].back_prev, 1));
        }
        self.opts[1].pos_prev = 0;
        self.opts[0].backs = self.reps;
        let mut len = len_end;
        loop {
            self.opts[len as usize % OPTS].price = INFINITY_PRICE;
            len -= 1;
            if len < 2 {
                break;
            }
        }
        for i in 0..REPS {
            let mut rep_len = rep_lens[i as usize];
            if rep_len < 2 {
                continue;
            }
            let price = rep_match_price + self.pure_rep_price(i, self.state, pos_state);
            loop {
                let cur_and_len_price = price + self.rep_len.price(rep_len, pos_state);
                let o = &mut self.opts[rep_len as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = 0;
                    o.back_prev = i;
                    o.prev_1_is_literal = false;
                }
                rep_len -= 1;
                if rep_len < 2 {
                    break;
                }
            }
        }
        let normal_match_price = match_price + bit_0_price(self.probs.is_rep[s]);
        let mut len = if rep_lens[0] >= 2 { rep_lens[0] + 1 } else { 2 };
        if len <= len_main {
            let mut i = 0;
            while len > self.matches[i].len {
                i += 1;
            }
            loop {
                let dist = self.matches[i].dist;
                let cur_and_len_price = normal_match_price + self.dist_len_price(dist, len, pos_state);
                let o = &mut self.opts[len as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = 0;
                    o.back_prev = dist + REPS;
                    o.prev_1_is_literal = false;
                }
                if len == self.matches[i].len {
                    i += 1;
                    if i == matches_count as usize {
                        break;
                    }
                }
                len += 1;
            }
        }
        Ok(len_end)
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn helper2(
        &mut self,
        reps: &mut [u32; 4],
        buf: usize,
        mut len_end: u32,
        position: u32,
        cur: u32,
        nice_len: u32,
        buf_avail_full: u32,
    ) -> u32 {
        let mut matches_count = self.matches_count;
        let mut new_len = self.longest_match_length;
        let mut pos_prev = self.opts[cur as usize % OPTS].pos_prev;
        let oc = self.opts[cur as usize % OPTS];
        let mut state;
        if oc.prev_1_is_literal {
            pos_prev -= 1;
            if oc.prev_2 {
                state = self.opts[oc.pos_prev_2 as usize % OPTS].state;
                if oc.back_prev_2 < REPS {
                    state.update_long_rep();
                } else {
                    state.update_match();
                }
            } else {
                state = self.opts[pos_prev as usize % OPTS].state;
            }
            state.update_literal();
        } else {
            state = self.opts[pos_prev as usize % OPTS].state;
        }
        if pos_prev == cur - 1 {
            if oc.is_short_rep() {
                state.update_short_rep();
            } else {
                state.update_literal();
            }
        } else {
            let pos;
            if oc.prev_1_is_literal && oc.prev_2 {
                pos_prev = oc.pos_prev_2;
                pos = oc.back_prev_2;
                state.update_long_rep();
            } else {
                pos = oc.back_prev;
                if pos < REPS {
                    state.update_long_rep();
                } else {
                    state.update_match();
                }
            }
            let backs = self.opts[pos_prev as usize % OPTS].backs;
            if pos < REPS {
                reps[0] = backs[pos as usize];
                let mut i = 1;
                while i <= pos as usize {
                    reps[i] = backs[i - 1];
                    i += 1;
                }
                while i < REPS as usize {
                    reps[i] = backs[i];
                    i += 1;
                }
            } else {
                reps[0] = pos - REPS;
                reps[1..].copy_from_slice(&backs[..3]);
            }
        }
        self.opts[cur as usize % OPTS].state = state;
        self.opts[cur as usize % OPTS].backs = *reps;
        let cur_price = self.opts[cur as usize % OPTS].price;
        let current_byte = self.mf.byte(buf);
        let match_byte = self.mf.byte(buf - reps[0] as usize - 1);
        let pos_state = (position & self.pos_mask) as usize % POS_STATES_MAX;
        let s = state.index();
        let cur_and_1_price = cur_price
            + bit_0_price(self.probs.is_match[s][pos_state])
            + self.literal_price(position, self.mf.byte(buf - 1), !state.is_literal(), match_byte, current_byte);
        let mut next_is_literal = false;
        let next = cur as usize + 1;
        if cur_and_1_price < self.opts[next % OPTS].price {
            self.opts[next % OPTS].price = cur_and_1_price;
            self.opts[next % OPTS].pos_prev = cur;
            self.opts[next % OPTS].make_literal();
            next_is_literal = true;
        }
        let match_price = cur_price + bit_1_price(self.probs.is_match[s][pos_state]);
        let rep_match_price = match_price + bit_1_price(self.probs.is_rep[s]);
        if match_byte == current_byte && !(self.opts[next % OPTS].pos_prev < cur && self.opts[next % OPTS].back_prev == 0) {
            let short_rep_price = rep_match_price + self.short_rep_price(state, pos_state);
            if short_rep_price <= self.opts[next % OPTS].price {
                self.opts[next % OPTS].price = short_rep_price;
                self.opts[next % OPTS].pos_prev = cur;
                self.opts[next % OPTS].make_short_rep();
                next_is_literal = true;
            }
        }
        if buf_avail_full < 2 {
            return len_end;
        }
        let buf_avail = buf_avail_full.min(nice_len);
        if !next_is_literal && match_byte != current_byte {
            let back = buf - reps[0] as usize - 1;
            let limit = buf_avail_full.min(nice_len + 1);
            let len_test = self.mf.common(buf, back, 1, limit) - 1;
            if len_test >= 2 {
                let mut state_2 = state;
                state_2.update_literal();
                let pos_state_next = ((position + 1) & self.pos_mask) as usize % POS_STATES_MAX;
                let next_rep_match_price = cur_and_1_price
                    + bit_1_price(self.probs.is_match[state_2.index()][pos_state_next])
                    + bit_1_price(self.probs.is_rep[state_2.index()]);
                let offset = cur + 1 + len_test;
                while len_end < offset {
                    len_end += 1;
                    self.opts[len_end as usize % OPTS].price = INFINITY_PRICE;
                }
                let cur_and_len_price = next_rep_match_price + self.rep_price(0, len_test, state_2, pos_state_next);
                let o = &mut self.opts[offset as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = cur + 1;
                    o.back_prev = 0;
                    o.prev_1_is_literal = true;
                    o.prev_2 = false;
                }
            }
        }
        let mut start_len = 2;
        for rep_index in 0..REPS {
            let back = buf - reps[rep_index as usize] as usize - 1;
            if self.not_equal_16(buf, back) {
                continue;
            }
            let mut len_test = self.mf.common(buf, back, 2, buf_avail);
            while len_end < cur + len_test {
                len_end += 1;
                self.opts[len_end as usize % OPTS].price = INFINITY_PRICE;
            }
            let len_test_temp = len_test;
            let price = rep_match_price + self.pure_rep_price(rep_index, state, pos_state);
            loop {
                let cur_and_len_price = price + self.rep_len.price(len_test, pos_state);
                let o = &mut self.opts[(cur + len_test) as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = cur;
                    o.back_prev = rep_index;
                    o.prev_1_is_literal = false;
                }
                len_test -= 1;
                if len_test < 2 {
                    break;
                }
            }
            len_test = len_test_temp;
            if rep_index == 0 {
                start_len = len_test + 1;
            }
            let mut len_test_2 = len_test + 1;
            let limit = buf_avail_full.min(len_test_2 + nice_len);
            if len_test_2 < limit {
                len_test_2 = self.mf.common(buf, back, len_test_2, limit);
            }
            len_test_2 -= len_test + 1;
            if len_test_2 >= 2 {
                let mut state_2 = state;
                state_2.update_long_rep();
                let mut pos_state_next = ((position + len_test) & self.pos_mask) as usize % POS_STATES_MAX;
                let cur_and_len_literal_price = price
                    + self.rep_len.price(len_test, pos_state)
                    + bit_0_price(self.probs.is_match[state_2.index()][pos_state_next])
                    + self.literal_price(
                        position + len_test,
                        self.mf.byte(buf + len_test as usize - 1),
                        true,
                        self.mf.byte(back + len_test as usize),
                        self.mf.byte(buf + len_test as usize),
                    );
                state_2.update_literal();
                pos_state_next = ((position + len_test + 1) & self.pos_mask) as usize % POS_STATES_MAX;
                let next_rep_match_price = cur_and_len_literal_price
                    + bit_1_price(self.probs.is_match[state_2.index()][pos_state_next])
                    + bit_1_price(self.probs.is_rep[state_2.index()]);
                let offset = cur + len_test + 1 + len_test_2;
                while len_end < offset {
                    len_end += 1;
                    self.opts[len_end as usize % OPTS].price = INFINITY_PRICE;
                }
                let cur_and_len_price = next_rep_match_price + self.rep_price(0, len_test_2, state_2, pos_state_next);
                let o = &mut self.opts[offset as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = cur + len_test + 1;
                    o.back_prev = 0;
                    o.prev_1_is_literal = true;
                    o.prev_2 = true;
                    o.pos_prev_2 = cur;
                    o.back_prev_2 = rep_index;
                }
            }
        }
        if new_len > buf_avail {
            new_len = buf_avail;
            matches_count = 0;
            while new_len > self.matches[matches_count as usize].len {
                matches_count += 1;
            }
            self.matches[matches_count as usize].len = new_len;
            matches_count += 1;
        }
        if new_len >= start_len {
            let normal_match_price = match_price + bit_0_price(self.probs.is_rep[s]);
            while len_end < cur + new_len {
                len_end += 1;
                self.opts[len_end as usize % OPTS].price = INFINITY_PRICE;
            }
            let mut i = 0;
            while start_len > self.matches[i].len {
                i += 1;
            }
            let mut len_test = start_len;
            loop {
                let cur_back = self.matches[i].dist;
                let mut cur_and_len_price = normal_match_price + self.dist_len_price(cur_back, len_test, pos_state);
                let o = &mut self.opts[(cur + len_test) as usize % OPTS];
                if cur_and_len_price < o.price {
                    o.price = cur_and_len_price;
                    o.pos_prev = cur;
                    o.back_prev = cur_back + REPS;
                    o.prev_1_is_literal = false;
                }
                if len_test == self.matches[i].len {
                    let back = buf - cur_back as usize - 1;
                    let mut len_test_2 = len_test + 1;
                    let limit = buf_avail_full.min(len_test_2 + nice_len);
                    if len_test_2 < limit {
                        len_test_2 = self.mf.common(buf, back, len_test_2, limit);
                    }
                    len_test_2 -= len_test + 1;
                    if len_test_2 >= 2 {
                        let mut state_2 = state;
                        state_2.update_match();
                        let mut pos_state_next = ((position + len_test) & self.pos_mask) as usize % POS_STATES_MAX;
                        let cur_and_len_literal_price = cur_and_len_price
                            + bit_0_price(self.probs.is_match[state_2.index()][pos_state_next])
                            + self.literal_price(
                                position + len_test,
                                self.mf.byte(buf + len_test as usize - 1),
                                true,
                                self.mf.byte(back + len_test as usize),
                                self.mf.byte(buf + len_test as usize),
                            );
                        state_2.update_literal();
                        pos_state_next = ((pos_state_next + 1) & self.pos_mask as usize) % POS_STATES_MAX;
                        let next_rep_match_price = cur_and_len_literal_price
                            + bit_1_price(self.probs.is_match[state_2.index()][pos_state_next])
                            + bit_1_price(self.probs.is_rep[state_2.index()]);
                        let offset = cur + len_test + 1 + len_test_2;
                        while len_end < offset {
                            len_end += 1;
                            self.opts[len_end as usize % OPTS].price = INFINITY_PRICE;
                        }
                        cur_and_len_price = next_rep_match_price + self.rep_price(0, len_test_2, state_2, pos_state_next);
                        let o = &mut self.opts[offset as usize % OPTS];
                        if cur_and_len_price < o.price {
                            o.price = cur_and_len_price;
                            o.pos_prev = cur + len_test + 1;
                            o.back_prev = 0;
                            o.prev_1_is_literal = true;
                            o.prev_2 = true;
                            o.pos_prev_2 = cur;
                            o.back_prev_2 = cur_back + REPS;
                        }
                    }
                    i += 1;
                    if i == matches_count as usize {
                        break;
                    }
                }
                len_test += 1;
            }
        }
        len_end
    }

    fn optimum_normal(&mut self, position: u32) -> (u32, u32) {
        if self.opts_end_index != self.opts_current_index {
            let o = self.opts[self.opts_current_index as usize % OPTS];
            let len = o.pos_prev - self.opts_current_index;
            self.opts_current_index = o.pos_prev;
            return (o.back_prev, len);
        }
        if self.mf.read_ahead == 0 {
            if self.match_price_count >= 1 << 7 {
                self.fill_dist_prices();
            }
            if self.align_price_count >= ALIGN_SIZE {
                self.fill_align_prices();
            }
        }
        let mut len_end = match self.helper1(position) {
            Ok(len_end) => len_end,
            Err(decision) => return decision,
        };
        let mut reps = self.reps;
        let mut cur = 1;
        while cur < len_end {
            let (longest, count) = self.find_matches();
            self.longest_match_length = longest;
            self.matches_count = count;
            if longest >= self.mf.nice_len {
                break;
            }
            let buf_avail_full = (self.mf.avail() + 1).min(OPTS - 1 - cur as usize) as u32;
            len_end = self.helper2(
                &mut reps,
                self.mf.read_pos - 1,
                len_end,
                position + cur,
                cur,
                self.mf.nice_len,
                buf_avail_full,
            );
            cur += 1;
        }
        let (back, len) = self.backward(cur);
        (back, len)
    }
}

/// The prices of distances (of their slots, and of the distances below `FULL_DISTANCES`).
/// [`Encoder::new`] calls it besides the parser (C12): the parser calls the method
/// `fill_dist_prices` alone, so that its code stays as it was (with the method called from
/// `new` as well, the library's xz rebuilds took up to 0.5% more instructions).
fn dist_prices(probs: &Probs, dist_table_size: u32, slot_prices: &mut [[u32; DIST_SLOTS]; DIST_STATES], prices: &mut [[u32; FULL_DISTANCES as usize]; DIST_STATES]) {
    for dist_state in 0..DIST_STATES {
        let slot_prices = &mut slot_prices[dist_state];
        for slot in 0..dist_table_size {
            slot_prices[slot as usize] = bittree_price(&probs.pos_slot[dist_state], 6, slot);
        }
        for slot in END_POS_MODEL_INDEX..dist_table_size {
            slot_prices[slot as usize] += direct_price(((slot >> 1) - 1) - ALIGN_BITS);
        }
        for i in 0..START_POS_MODEL_INDEX {
            prices[dist_state][i as usize] = slot_prices[i as usize];
        }
    }
    for i in START_POS_MODEL_INDEX..FULL_DISTANCES {
        let slot = dist_slot(i);
        let footer_bits = (slot >> 1) - 1;
        let base = (2 | (slot & 1)) << footer_bits;
        let price = reverse_price(&probs.pos_special[(base - slot) as usize..], footer_bits, i - base);
        for dist_state in 0..DIST_STATES {
            prices[dist_state][i as usize] = price + slot_prices[dist_state][slot as usize];
        }
    }
}

/// The prices of the align bits of distances (as [`dist_prices`]).
fn align_prices(probs: &Probs, prices: &mut [u32; ALIGN_SIZE as usize]) {
    for i in 0..ALIGN_SIZE {
        prices[i as usize] = reverse_price(&probs.pos_align, ALIGN_BITS, i);
    }
}

/// Codes a literal in the context of the byte at rep0 (liblzma's `literal_matched`).
fn literal_matched(rc: &mut RangeEncoder, probs: &mut [u16], match_byte: u32, symbol: u32) {
    let mut offset = 0x100u32;
    let mut symbol = symbol + (1 << 8);
    let mut match_byte = match_byte;
    loop {
        match_byte <<= 1;
        let match_bit = match_byte & offset;
        let index = offset + match_bit + (symbol >> 8);
        let bit = (symbol >> 7) & 1;
        rc.bit(&mut probs[index as usize], bit);
        symbol <<= 1;
        offset &= !(match_byte ^ symbol);
        if symbol >= 1 << 16 {
            break;
        }
    }
}

/// The bytes [`lzma2`] allocates besides its output for a block of `len` bytes with options
/// `o`: its encoder's tables, none for blocks of at most 5 bytes (stored, without an encoder).
pub(crate) fn memory(o: Options, len: usize) -> usize {
    const FIXED: usize = size_of::<Probs>() + 2 * size_of::<[[u32; LEN_SYMBOLS]; POS_STATES_MAX]>() + size_of::<[Optimal; OPTS]>() + (1 << 17);
    if len <= 5 {
        return 0;
    }
    let lit = (0x300usize << (o.props.lc + o.props.lp)) * size_of::<u16>();
    MatchFinder::memory(o.mf, o.dict_size, len).saturating_add(FIXED + lit)
}

/// The LZMA2 data of `data` with options `o`, ending with the end marker (liblzma's LZMA2
/// encoder for one block); `None` once it holds more than `limit` bytes. With `room`, room for
/// the most it may hold (a chunk past the limit at most) is made at once, not grown by doubling
/// ([`crate::encode_memory`]).
///
/// The encoder is taken from `kept` (made for the first block) and left there for the next
/// block of the stream, with the same options; the caller drops it where its tables must not be
/// held.
#[allow(clippy::disallowed_methods)] // a block of 5 bytes at most, stored; the rest within the room reserved fallibly (`data_room`, C16) or through `put`
pub(crate) fn lzma2<'a>(data: &'a [u8], o: Options, limit: usize, room: bool, kept: &mut Option<Encoder<'a>>) -> Option<Vec<u8>> {
    #[cfg(test)]
    watched::count(data);
    // The range coder's flush writes 5 bytes at least: a block of 5 or fewer is stored (or,
    // empty, the end marker alone) whatever the tables, so none are made.
    if data.len() <= 5 {
        let mut out = Vec::with_capacity(data.len() + 4);
        if let Some(last) = data.len().checked_sub(1) {
            #[allow(clippy::cast_possible_truncation)] // at most 4
            out.extend_from_slice(&[1, 0, last as u8]);
            out.extend_from_slice(data);
        }
        out.push(0);
        return Some(out);
    }
    let e = match kept {
        Some(e) => {
            debug_assert_eq!(e.opts_cfg, o);
            e.next_block(data);
            e
        }
        None => kept.insert(Encoder::new(data, o)),
    };
    // Its writes grow `out` as they would themselves, or else exactly; `None` where it cannot
    // grow (C16: on 32-bit targets, past 1 GiB it panicked or aborted).
    let mut out = Vec::new();
    if room {
        out.try_reserve_exact(crate::data_room(data.len(), limit)).ok()?;
    }
    let mut need_properties = true;
    let mut need_state_reset = false;
    let mut need_dictionary_reset = true;
    loop {
        if e.unencoded() == 0 {
            crate::put(&mut out, &[0])?;
            return Some(out);
        }
        if out.len() > limit {
            return None;
        }
        if need_state_reset {
            e.reset();
        }
        e.rc.out.clear();
        let start = e.position();
        let left = UNCOMPRESSED_MAX;
        let limit = if left < MATCH_LEN_MAX as usize { 0 } else { start + left - MATCH_LEN_MAX as usize };
        e.encode_chunk(limit);
        let mut uncompressed = e.position() - start;
        let compressed = e.rc.out.len();
        if compressed >= uncompressed {
            uncompressed += e.mf.read_ahead as usize;
            e.mf.read_ahead = 0;
            crate::put(&mut out, &[if need_dictionary_reset { 1 } else { 2 }])?;
            need_dictionary_reset = false;
            crate::put(&mut out, &((uncompressed - 1) as u16).to_be_bytes())?;
            let end = e.mf.read_pos;
            crate::put(&mut out, &data[end - uncompressed..end])?;
            need_state_reset = true;
            continue;
        }
        let control: u8 = if need_properties {
            if need_dictionary_reset { 0x80 + (3 << 5) } else { 0x80 + (2 << 5) }
        } else if need_state_reset {
            0x80 + (1 << 5)
        } else {
            0x80
        };
        let u = uncompressed - 1;
        crate::put(&mut out, &[control + (u >> 16) as u8])?;
        crate::put(&mut out, &((u & 0xffff) as u16).to_be_bytes())?;
        crate::put(&mut out, &((compressed - 1) as u16).to_be_bytes())?;
        if need_properties {
            crate::put(&mut out, &[o.props.byte()])?;
        }
        need_properties = false;
        need_state_reset = false;
        need_dictionary_reset = false;
        crate::put(&mut out, &e.rc.out)?;
    }
}

/// Tests: how many blocks inside one text [`lzma2`] codes, whatever other tests code meanwhile
/// (council round 5: Sol L1: a block past the limit was coded twice).
#[cfg(test)]
pub(crate) mod watched {
    use core::sync::atomic::{AtomicUsize, Ordering};

    static START: AtomicUsize = AtomicUsize::new(0);
    static END: AtomicUsize = AtomicUsize::new(0);
    static CODED: AtomicUsize = AtomicUsize::new(0);

    /// Counts from now the blocks coded inside `text` (one test at a time watches).
    pub(crate) fn watch(text: &[u8]) {
        CODED.store(0, Ordering::SeqCst);
        START.store(text.as_ptr() as usize, Ordering::SeqCst);
        END.store(text.as_ptr() as usize + text.len(), Ordering::SeqCst);
    }

    pub(super) fn count(block: &[u8]) {
        let at = block.as_ptr() as usize;
        if !block.is_empty() && (START.load(Ordering::SeqCst)..END.load(Ordering::SeqCst)).contains(&at) {
            CODED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The blocks coded since [`watch`].
    pub(crate) fn coded() -> usize {
        CODED.load(Ordering::SeqCst)
    }
}

/// One encoder through the blocks of a stream (C12): each block coded as by an encoder of its
/// own, from the state that encoder starts in, with setup work in proportion to the block.
#[cfg(test)]
mod reuse_tests {
    use super::{Encoder, OPTS, Options, lzma2};
    use alloc::vec::Vec;

    /// Text, runs and noise, `len` bytes.
    fn mixed(len: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let words: [&[u8]; 6] = [b"delta ", b"of ", b"blocks ", b"\n", b"{\"k\": 12, ", b"the "];
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            match x % 7 {
                0 => out.extend(core::iter::repeat_n(x.to_le_bytes()[2], (x >> 40) as usize % 300)),
                1 => out.extend_from_slice(&x.to_le_bytes()),
                _ => out.extend_from_slice(words[(x >> 8) as usize % words.len()]),
            }
        }
        out.truncate(len);
        out
    }

    /// The settings to try: the hash chains of presets 0 and 1 (fast parser), and binary trees
    /// with the normal parser (2e, as in the slow fuzz units, and 6); under Miri preset 0 and 2e
    /// with a dictionary of 4 KiB (the smallest tables).
    fn options() -> Vec<Options> {
        if cfg!(miri) {
            let mut small = Options::preset(2, true);
            small.dict_size = 1 << 12;
            return [Options::preset(0, false), small].into();
        }
        [(0, false), (1, false), (2, true), (6, false)].iter().map(|&(level, extreme)| Options::preset(level, extreme)).collect()
    }

    /// Block lengths: many tiny ones (stored ones of 5 bytes and less among them) and then large
    /// ones (past the hash table's sixteenth, preset 0's dictionary and an LZMA2 chunk's 2 MiB of
    /// input), and the other way round.
    fn lengths() -> [Vec<usize>; 2] {
        let mut tiny = Vec::new();
        for k in 0..if cfg!(miri) { 12 } else { 200 } {
            tiny.push([6, 7, 1, 5, 9, 64, 3, 6, 300, 6, 2, 17][k % 12]);
        }
        let large: Vec<usize> = if cfg!(miri) { [700, 40].into() } else { [4_100, (256 << 10) + 3, 3_000, (2 << 20) + 17, 600_000].into() };
        let mut up = tiny.clone();
        up.extend(&large);
        let mut down = large;
        down.extend(&tiny);
        [up, down]
    }

    #[test]
    fn blocks_through_one_encoder_are_as_through_new_ones() {
        for lengths in lengths() {
            let text = mixed(lengths.iter().sum());
            let mut blocks = Vec::new();
            let mut at = 0;
            for &len in &lengths {
                blocks.push(&text[at..at + len]);
                at += len;
            }
            for o in options() {
                // The output: one encoder kept through the blocks, a new one for each.
                let mut kept = None;
                for (k, block) in blocks.iter().enumerate() {
                    let fresh = lzma2(block, o, usize::MAX, false, &mut None);
                    assert!(lzma2(block, o, usize::MAX, false, &mut kept) == fresh, "{o:?}: block {k} of {}", block.len());
                }
                // The state the kept encoder takes each block in: a new encoder's.
                let mut kept: Option<Encoder<'_>> = None;
                for (k, block) in blocks.iter().enumerate() {
                    if let Some(e) = kept.as_mut() {
                        e.next_block(block);
                        assert!(e.same_as(&Encoder::new(block, o)), "{o:?}: block {k} of {}", block.len());
                    }
                    lzma2(block, o, usize::MAX, false, &mut kept);
                }
            }
        }
    }

    /// A block of a few bytes sets up a few entries for each (C11, item 4: the fuzz unit of 16
    /// bytes coded 64 KiB of zeros in blocks of 6 at preset 2e, each block clearing a hash table
    /// of 4.4 MB, 6.5 s): at most 16 for each byte and 4096 a block, besides the tables of a new
    /// encoder for the first block and for one after each time the stream's buffer grows (the
    /// encoder is dropped then: [`crate::encode_with`]). Counted on this thread (one thread codes
    /// the stream).
    #[test]
    #[cfg_attr(miri, ignore = "the tables of presets 2 to 6 (4 to 17 MB each) are too much for Miri")]
    fn tiny_blocks_set_up_in_proportion_to_their_length() {
        let zeros = alloc::vec![0u8; 64 << 10];
        for (level, extreme) in [(2, true), (0, false), (1, false), (6, false)] {
            let o = Options::preset(level, extreme);
            for block in [6usize, 7, 40, 200] {
                let params = crate::Params { level, extreme, check: crate::checks::SHA256, block_size: block as u64 };
                crate::mf::setup::take();
                let stream = crate::encode_threads(&zeros, params, (1, usize::MAX), usize::MAX).expect("a stream");
                let written = crate::mf::setup::take();
                // The stream's buffer starts at a third of the text and doubles.
                let growths = (stream.len() / (zeros.len() / 3 + 64)).checked_ilog2().map_or(0, |g| g as usize + 1);
                let new = crate::mf::MatchFinder::memory(o.mf, o.dict_size, block) / 4 + OPTS + 4096;
                let most = new * (1 + growths) + zeros.len().div_ceil(block) * (16 * block + 4096);
                assert!(written <= most, "preset {level} extreme {extreme}, blocks of {block}: {written} entries set up, more than {most}");
            }
        }
    }
}
