//! Operation model: how literals and copies are turned into bits.
//!
//! The base is consumed through a cursor. Most edits continue right where the last
//! base copy ended, so a copy at the cursor (`Rep(0)`) is the cheapest operation,
//! jumps back to recently used cursors come next, and fresh base offsets are coded
//! as a signed distance from the cursor rather than as absolute positions.

use crate::Error;
use crate::model::{BitTree, LitCoder, NumCoder, NumPrices};
use crate::rc::{Decoder, Encoder, Prob, price};
use std::cell::Cell;
use std::sync::OnceLock;

/// Update count the trained priors start with, so they still adapt quickly.
const PRIOR_COUNT: u16 = 2;

pub(crate) const REPS: usize = 4;
/// Whether a target copy may repeat the previous target distance with a single flag.
const TARGET_REP: bool = true;
/// How many target distances before the last one a target copy may name by index.
pub(crate) const OLDER_TARGETS: usize = 3;
/// `Src::Rep(DIAGONAL)` continues the base where the cursor would be had the literals since
/// the last copy replaced base bytes one for one: the cheap way back after a substitution.
pub(crate) const DIAGONAL: usize = REPS;
/// Copies at least this long move the alignment cursor.
const ANCHOR_LEN: usize = 32;
/// Copies starting this close to the cursor move it too.
const ANCHOR_NEAR: usize = 64;
pub(crate) const MIN_BASE_COPY: usize = 4;
pub(crate) const MIN_TARGET_COPY: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Src {
    Rep(usize),
    Base(usize),
    Target(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Lit = 0,
    Rep0 = 1,
    Rep = 2,
    Base = 3,
    Target = 4,
}

const CLASSES: usize = 5;
const STATES: usize = CLASSES * CLASSES;
const FLAG_CLASSES: usize = 4;

/// Classes of a byte in binary data, for the copy flag: zero, `FF`, below `10`, other ASCII,
/// other high.
const BINARY_CLASSES: usize = 5;

/// [`BINARY_CLASSES`] of each byte value.
const BINARY_CLASS: [u8; 256] = {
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

/// The copy-flag context of binary data from a [`lit_pair`]: the classes of the two bytes
/// before.
#[inline]
const fn binary_flag_class(ctx: u16) -> usize {
    BINARY_CLASS[(ctx & 0xff) as usize] as usize * BINARY_CLASSES
        + BINARY_CLASS[(ctx >> 8) as usize] as usize
}

/// Class of the byte before a position, for the copy flag: letters, digits, white space,
/// other. Literal runs tend to end at word boundaries.
const fn flag_class(before: u8) -> usize {
    match before {
        b'a'..=b'z' | b'A'..=b'Z' | b'_' => 0,
        b'0'..=b'9' => 1,
        b' ' | b'\t' | b'\n' => 2,
        _ => 3,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    context: u8,
    pub(crate) reps: [usize; REPS],
    /// Where the last base copy ended, anchored or not.
    last_end: usize,
    target_dist: usize,
    /// Target distances used before `target_dist`, most recent first (0: none).
    older_targets: [u32; OLDER_TARGETS],
    /// Offset of the last base copy from the cursor it was coded against.
    base_delta: isize,
    run: usize,
    kind: u8,
}

impl State {
    /// The state at the start of a stream whose base cursor starts at `cursor`.
    pub(crate) const fn at(cursor: usize) -> Self {
        let mut st = Self::new();
        st.reps[0] = cursor;
        st.last_end = cursor;
        st
    }

    pub(crate) const fn new() -> Self {
        Self {
            context: 0,
            reps: [0; REPS],
            last_end: 0,
            target_dist: 0,
            older_targets: [0; OLDER_TARGETS],
            base_delta: 0,
            run: 0,
            kind: 0,
        }
    }

    fn push(&mut self, class: Class) {
        if class != Class::Lit {
            self.run = 0;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            self.context = ((usize::from(self.context) % CLASSES) * CLASSES + class as usize) as u8;
        }
    }

    /// Whether a copy is long or close enough to become the new alignment cursor.
    /// Short copies from elsewhere borrow a phrase without losing the alignment.
    fn anchors(&self, offset: usize, len: usize) -> bool {
        len >= ANCHOR_LEN || offset.abs_diff(self.reps[0]) <= ANCHOR_NEAR
    }

    pub(crate) fn push_literal(&mut self) {
        self.push_literals(1);
    }

    pub(crate) fn push_literals(&mut self, count: usize) {
        self.run += count;
        self.push(Class::Lit);
    }

    /// Base position on the diagonal through the end of the last base copy, if literals
    /// were coded since.
    #[inline]
    pub(crate) fn diagonal(&self) -> Option<usize> {
        (self.run > 0).then(|| self.last_end + self.run)
    }

    /// Base position on the diagonal through the end of the last base copy, at the next
    /// output byte.
    pub(crate) const fn diagonal_start(&self) -> usize {
        self.last_end + self.run
    }

    /// The operation context: the last two operation classes.
    const fn ctx(&self) -> usize {
        self.context as usize
    }

    fn last(&self) -> usize {
        usize::from(self.context) % CLASSES
    }

    /// The byte a literal right after a copy is predicted to resemble: the one the copy
    /// would have continued with. `history` is the output so far.
    #[inline]
    pub(crate) fn match_byte(&self, base: &[u8], history: &[u8]) -> Option<u8> {
        match self.last() {
            l if l == Class::Lit as usize => None,
            l if l == Class::Target as usize => history
                .len()
                .checked_sub(self.target_dist)
                .map(|p| history[p]),
            _ => base.get(self.last_end).copied(),
        }
    }

    /// The cheapest equivalent way to name a base copy in this state.
    #[inline]
    pub(crate) fn canonical(&self, src: Src) -> Src {
        match src {
            Src::Base(offset) => self.reps.iter().position(|&r| r == offset).map_or_else(
                || {
                    if self.diagonal() == Some(offset) {
                        Src::Rep(DIAGONAL)
                    } else {
                        src
                    }
                },
                Src::Rep,
            ),
            _ => src,
        }
    }

    /// Base offset a copy reads from.
    pub(crate) fn base_offset(&self, copy: Src) -> Option<usize> {
        match copy {
            Src::Rep(DIAGONAL) => self.diagonal(),
            Src::Rep(i) => Some(self.reps[i]),
            Src::Base(offset) => Some(offset),
            Src::Target(_) => None,
        }
    }

    /// The last target copy's distance, 0 before the first.
    pub(crate) const fn target_dist(&self) -> usize {
        self.target_dist
    }

    /// Target distances used before the last one, most recent first (0: none).
    pub(crate) fn older_targets(&self) -> [usize; OLDER_TARGETS] {
        self.older_targets.map(|d| d as usize)
    }

    /// Whether a target copy at `dist` repeats one of the last four target distances. Such a
    /// copy may be as short as one byte.
    pub(crate) fn repeats_target(&self, dist: usize) -> bool {
        dist != 0 && dist == self.target_dist
    }

    /// The shortest copy from `src` the coder can express.
    pub(crate) fn min_len(&self, src: Src) -> usize {
        match src {
            Src::Rep(_) => 1,
            Src::Base(_) => MIN_BASE_COPY,
            Src::Target(dist) if self.repeats_target(dist) => 1,
            Src::Target(_) => MIN_TARGET_COPY,
        }
    }

    /// Which of the older target distances `dist` is.
    fn older_target(&self, dist: usize) -> Option<usize> {
        self.older_targets
            .iter()
            .position(|&d| d as usize == dist)
            .filter(|_| dist != 0)
    }

    /// The base position at the same offset from the cursor as the last base copy had.
    pub(crate) fn repeat_delta(&self) -> Option<usize> {
        self.reps[0]
            .checked_add_signed(self.base_delta)
            .filter(|_| self.base_delta != 0)
    }

    /// Literals coded since the last copy.
    pub(crate) const fn run(&self) -> usize {
        self.run
    }

    /// Kind of the last copy for the fast layout's contexts: 0 none yet, 1 cursor, 2 other
    /// repeat, 3 diagonal, 4 base, 5 target.
    pub(crate) const fn kind(&self) -> usize {
        self.kind as usize
    }

    #[inline(always)]
    pub(crate) fn apply(&mut self, copy: Src, len: usize) {
        self.kind = match copy {
            Src::Rep(0) => 1,
            Src::Rep(DIAGONAL) => 3,
            Src::Rep(_) => 2,
            Src::Base(_) => 4,
            Src::Target(_) => 5,
        };
        match copy {
            Src::Rep(0) => {
                self.reps[0] += len;
                self.last_end = self.reps[0];
                self.push(Class::Rep0);
            }
            Src::Rep(DIAGONAL) => {
                let start = self.last_end + self.run;
                if start == self.reps[0] + self.run || self.anchors(start, len) {
                    self.reps[0] = start + len;
                } else {
                    self.reps[1] = start + len;
                }
                self.last_end = start + len;
                self.push(Class::Rep0);
            }
            Src::Rep(i) => {
                let cursor = self.reps[i] + len;
                self.last_end = cursor;
                let r = self.reps;
                let (a, b) = if self.anchors(r[i], len) {
                    (cursor, r[0])
                } else {
                    (r[0], cursor)
                };
                self.reps = [
                    a,
                    b,
                    if i >= 2 { r[1] } else { r[2] },
                    if i >= 3 { r[2] } else { r[3] },
                ];
                self.push(Class::Rep);
            }
            Src::Base(offset) => {
                #[allow(clippy::cast_possible_wrap)]
                {
                    self.base_delta = offset.wrapping_sub(self.reps[0]) as isize;
                }
                self.last_end = offset + len;
                let r = self.reps;
                self.reps = if self.anchors(offset, len) {
                    [offset + len, r[0], r[1], r[2]]
                } else {
                    [r[0], offset + len, r[1], r[2]]
                };
                self.push(Class::Base);
            }
            Src::Target(dist) => {
                if dist != self.target_dist {
                    let k = self.older_target(dist).unwrap_or(OLDER_TARGETS - 1);
                    let o = self.older_targets;
                    self.older_targets = [
                        // Distances beyond 32 bits are not remembered.
                        u32::try_from(self.target_dist).unwrap_or(0),
                        if k >= 1 { o[0] } else { o[1] },
                        if k >= 2 { o[1] } else { o[2] },
                    ];
                }
                self.target_dist = dist;
                // A target copy counts as a substitution on the diagonal, like literals.
                self.last_end += self.run + len;
                self.push(Class::Target);
            }
        }
    }
}

/// Every adaptive probability outside the literal model.
#[derive(Clone, Debug)]
struct OpProbs {
    /// The copy flag after a letter; `is_copy_by` after the other byte classes.
    is_copy: [Prob; STATES],
    is_copy_by: [[Prob; STATES]; FLAG_CLASSES - 1],
    /// The copy flag in binary data, by [`binary_flag_class`].
    is_copy_binary: [[Prob; STATES]; BINARY_CLASSES * BINARY_CLASSES],
    /// Whether the copy flag is in the context of binary data.
    binary: bool,
    is_rep0: [Prob; STATES],
    is_rep: [Prob; STATES],
    is_target: [Prob; STATES],
    is_target_rep: [Prob; STATES],
    is_target_old: [Prob; STATES],
    target_old_index: BitTree<4>,
    /// Lengths of target copies at a repeated distance, from 1.
    len_target_rep: NumCoder,
    is_delta_rep: [Prob; STATES],
    rep_index: [BitTree<4>; CLASSES],
    sign: [Prob; 2],
    base_dist: NumCoder,
    target_dist: NumCoder,
    len: [NumCoder; 4],
    lit_run: [NumCoder; CLASSES],
}

impl OpProbs {
    fn cold() -> Self {
        Self {
            is_copy: [0; STATES],
            is_copy_by: [[0; STATES]; FLAG_CLASSES - 1],
            is_copy_binary: [[0; STATES]; BINARY_CLASSES * BINARY_CLASSES],
            binary: false,
            is_rep0: [0; STATES],
            is_rep: [0; STATES],
            is_target: [0; STATES],
            is_target_rep: [0; STATES],
            is_target_old: [0; STATES],
            target_old_index: BitTree::new(),
            len_target_rep: NumCoder::new(),
            is_delta_rep: [0; STATES],
            rep_index: std::array::from_fn(|_| BitTree::new()),
            sign: [0; 2],
            base_dist: NumCoder::new(),
            target_dist: NumCoder::new(),
            len: std::array::from_fn(|_| NumCoder::new()),
            lit_run: std::array::from_fn(|_| NumCoder::new()),
        }
    }

    /// Calls `f` on every probability, in a fixed order.
    fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        for table in [
            &mut self.is_copy,
            &mut self.is_rep0,
            &mut self.is_rep,
            &mut self.is_target,
        ] {
            table.iter_mut().for_each(&mut *f);
        }
        for tree in &mut self.rep_index {
            tree.visit(f);
        }
        self.sign.iter_mut().for_each(&mut *f);
        self.base_dist.visit(f);
        self.target_dist.visit(f);
        for coder in self.len.iter_mut().chain(&mut self.lit_run) {
            coder.visit(f);
        }
        self.is_target_rep.iter_mut().for_each(&mut *f);
        self.is_delta_rep.iter_mut().for_each(&mut *f);
        for table in &mut self.is_copy_by {
            table.iter_mut().for_each(&mut *f);
        }
        self.is_target_old.iter_mut().for_each(&mut *f);
        self.target_old_index.visit(f);
        self.len_target_rep.visit(f);
    }

    /// The copy flag in operation context `context` after the bytes `ctx` ([`lit_pair`]).
    #[inline]
    fn copy_flag(&mut self, context: usize, ctx: u16) -> &mut Prob {
        if self.binary {
            return &mut self.is_copy_binary[binary_flag_class(ctx)][context];
        }
        match flag_class(before_byte(ctx)) {
            0 => &mut self.is_copy[context],
            c => &mut self.is_copy_by[c - 1][context],
        }
    }

    #[inline]
    fn copy_flag_ref(&self, context: usize, ctx: u16) -> &Prob {
        if self.binary {
            return &self.is_copy_binary[binary_flag_class(ctx)][context];
        }
        match flag_class(before_byte(ctx)) {
            0 => &self.is_copy[context],
            c => &self.is_copy_by[c - 1][context],
        }
    }

    /// The probabilities the trained priors start from.
    fn trained() -> &'static Self {
        static TRAINED: OnceLock<OpProbs> = OnceLock::new();
        TRAINED.get_or_init(|| {
            let mut probs = Self::cold();
            let mut i = 0;
            // (The binary copy flags start from the trained flags after "other" bytes, below.)
            probs.visit(&mut |p| {
                if let Some(&prior) = crate::priors::PRIORS.get(i)
                    && prior != 0
                {
                    *p = crate::rc::make_prob(prior, PRIOR_COUNT);
                }
                i += 1;
            });
            probs.is_copy_binary = [probs.is_copy_by[FLAG_CLASSES - 2]; BINARY_CLASSES * BINARY_CLASSES];
            probs
        })
    }
}

#[derive(Debug)]
pub(crate) struct Model {
    p: OpProbs,
    lit: LitCoder,
    len_cache: [[Cell<(u32, u32)>; LEN_CACHE]; 5],
    /// The same prices as plain rows, each valid for a prefix of values in one epoch.
    len_rows: [[u32; LEN_CACHE]; 5],
    len_rows_valid: [(u32, usize); 5],
    base_dist_prices: NumPrices,
    target_dist_prices: NumPrices,
    epoch: u32,
    copies: u32,
}

impl Model {
    /// A model starting from the trained priors. Literal statistics are learned from the base
    /// separately, by [`Model::seed_literals`].
    pub(crate) fn new() -> Self {
        Self {
            p: OpProbs::trained().clone(),
            lit: LitCoder::new(),
            len_cache: std::array::from_fn(|_| std::array::from_fn(|_| Cell::new((0, u32::MAX)))),
            len_rows: [[0; LEN_CACHE]; 5],
            len_rows_valid: [(u32::MAX, 0); 5],
            base_dist_prices: NumPrices::new(),
            target_dist_prices: NumPrices::new(),
            epoch: 0,
            copies: 0,
        }
    }

    /// Uses the models `models` names.
    pub(crate) fn set_up(&mut self, models: InlineModels) {
        self.p.binary = models.binary;
        if models.mixed {
            self.lit.mix_binary();
        }
    }

    /// Learns literal statistics from `base`. Must happen before the first literal is coded;
    /// the decoder does it lazily, so deltas without literals skip it.
    pub(crate) fn seed_literals(&mut self, base: &[u8]) {
        if !self.lit.is_seeded() {
            self.lit.seed_from(base_sample(base));
        }
    }

    /// Every operation probability in a fixed order, for training priors.
    #[cfg(feature = "research")]
    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        self.p.visit(f);
    }

    pub(crate) fn encode_literal(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        ctx: u16,
        byte: u8,
        matched: Option<u8>,
    ) {
        enc.bit(self.p.copy_flag(st.ctx(), ctx), false);
        if self.lit.mixes() {
            self.lit
                .encode_mixed(enc, before_byte(ctx), earlier_byte(ctx), byte, matched);
        } else {
            self.lit.encode(enc, before_byte(ctx), byte, matched);
        }
        st.push_literal();
    }

    /// Allocates the literal table for context `ctx` ahead of pricing it.
    pub(crate) fn prepare_literal(&mut self, ctx: u16) {
        self.lit.prepare(before_byte(ctx));
    }

    #[cfg(feature = "research")]
    pub(crate) fn literal_flag_price(&self, st: &State) -> u32 {
        price(self.p.is_copy[st.ctx()], false)
    }

    pub(crate) fn literal_price(
        &mut self,
        st: &State,
        ctx: u16,
        byte: u8,
        matched: Option<u8>,
    ) -> u32 {
        let literal = if self.lit.mixes() {
            self.lit
                .price_mixed(before_byte(ctx), earlier_byte(ctx), byte, matched)
        } else {
            self.lit.price(before_byte(ctx), byte, matched)
        };
        price(*self.p.copy_flag_ref(st.ctx(), ctx), false) + literal
    }

    pub(crate) fn encode_copy(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        copy: Src,
        len: usize,
        ctx: u16,
    ) {
        enc.bit(self.p.copy_flag(st.ctx(), ctx), true);
        self.encode_copy_body(enc, st, copy, len);
    }

    /// Codes the number of literals before the next copy, in the separated-literal layout.
    pub(crate) fn encode_literal_run(&mut self, enc: &mut Encoder, st: &mut State, run: usize) {
        self.p.lit_run[st.last()].encode(enc, run as u64);
        if run > 0 {
            st.push_literals(run);
        }
    }

    /// Bumps the price epoch after a copy has updated the model.
    fn after_copy(&mut self) {
        self.copies += 1;
        if self.copies.is_multiple_of(EPOCH_COPIES) {
            self.epoch += 1;
        }
    }

    /// Codes a copy without the decision that it is one.
    pub(crate) fn encode_copy_body(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        copy: Src,
        len: usize,
    ) {
        let s = st.ctx();
        let last = st.last();
        match copy {
            Src::Rep(0) => {
                enc.bit(&mut self.p.is_rep0[s], true);
                self.p.len[0].encode(enc, len as u64 - 1);
            }
            Src::Rep(i) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], true);
                self.p.rep_index[last].encode(enc, i - 1);
                self.p.len[1].encode(enc, len as u64 - 1);
            }
            Src::Base(offset) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], false);
                enc.bit(&mut self.p.is_target[s], false);
                if let Some(repeat) = st.repeat_delta() {
                    enc.bit(&mut self.p.is_delta_rep[s], offset == repeat);
                    if offset == repeat {
                        self.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
                        st.apply(copy, len);
                        self.after_copy();
                        return;
                    }
                }
                let cursor = st.reps[0];
                let back = offset < cursor;
                enc.bit(
                    &mut self.p.sign[usize::from(last == Class::Lit as usize)],
                    back,
                );
                let dist = if back {
                    cursor - offset
                } else {
                    offset - cursor
                };
                self.p.base_dist.encode(enc, dist as u64 - 1);
                self.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
            }
            Src::Target(dist) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], false);
                enc.bit(&mut self.p.is_target[s], true);
                let repeat = dist == st.target_dist;
                if TARGET_REP {
                    enc.bit(&mut self.p.is_target_rep[s], repeat);
                }
                if !(TARGET_REP && repeat) {
                    let older = st.older_target(dist);
                    if st.older_targets[0] != 0 {
                        enc.bit(&mut self.p.is_target_old[s], older.is_some());
                    }
                    match older {
                        Some(k) => self.p.target_old_index.encode(enc, k),
                        None => self.p.target_dist.encode(enc, dist as u64 - 1),
                    }
                }
                if st.repeats_target(dist) {
                    self.p.len_target_rep.encode(enc, len as u64 - 1);
                } else {
                    self.p.len[3].encode(enc, (len - MIN_TARGET_COPY) as u64);
                }
            }
        }
        st.apply(copy, len);
        self.after_copy();
    }

    /// Price split into (flags, distance, length) for research statistics.
    #[cfg(feature = "research")]
    pub(crate) fn copy_price_parts(&self, st: &State, copy: Src, len: usize) -> [u32; 3] {
        let (dist, length) = match copy {
            Src::Rep(0) => (0, self.p.len[0].price(len as u64 - 1)),
            Src::Rep(i) => (
                self.p.rep_index[st.last()].price(i - 1),
                self.p.len[1].price(len as u64 - 1),
            ),
            Src::Base(offset) => {
                let d = offset.abs_diff(st.reps[0]);
                (
                    price(
                        self.p.sign[usize::from(st.last() == Class::Lit as usize)],
                        offset < st.reps[0],
                    ) + self.p.base_dist.price(d as u64 - 1),
                    self.p.len[2].price((len - MIN_BASE_COPY) as u64),
                )
            }
            Src::Target(d) => (
                self.p.target_dist.price(d as u64 - 1),
                self.len_price(st, copy, len),
            ),
        };
        [self.copy_price(st, copy, len) - dist - length, dist, length]
    }

    #[cfg(feature = "research")]
    pub(crate) fn copy_price(&self, st: &State, copy: Src, len: usize) -> u32 {
        self.src_price(st, copy, 0) + self.len_price(st, copy, len)
    }

    /// Price of announcing a copy and its source, without the length.
    pub(crate) fn src_price(&self, st: &State, copy: Src, ctx: u16) -> u32 {
        let s = st.ctx();
        let last = st.last();
        let mut total = price(*self.p.copy_flag_ref(s, ctx), true);
        match copy {
            Src::Rep(0) => {
                total += price(self.p.is_rep0[s], true);
            }
            Src::Rep(i) => {
                total += price(self.p.is_rep0[s], false)
                    + price(self.p.is_rep[s], true)
                    + self.p.rep_index[last].price(i - 1);
            }
            Src::Base(offset) => {
                let cursor = st.reps[0];
                let back = offset < cursor;
                let dist = if back {
                    cursor - offset
                } else {
                    offset - cursor
                };
                total += price(self.p.is_rep0[s], false)
                    + price(self.p.is_rep[s], false)
                    + price(self.p.is_target[s], false);
                if let Some(repeat) = st.repeat_delta() {
                    if offset == repeat {
                        return total + price(self.p.is_delta_rep[s], true);
                    }
                    total += price(self.p.is_delta_rep[s], false);
                }
                total += price(self.p.sign[usize::from(last == Class::Lit as usize)], back)
                    + self.p.base_dist.cached_price(
                        dist as u64 - 1,
                        &self.base_dist_prices,
                        self.epoch,
                    );
            }
            Src::Target(dist) => {
                total += price(self.p.is_rep0[s], false)
                    + price(self.p.is_rep[s], false)
                    + price(self.p.is_target[s], true)
                    + if !TARGET_REP {
                        self.p.target_dist.cached_price(
                            dist as u64 - 1,
                            &self.target_dist_prices,
                            self.epoch,
                        )
                    } else if dist == st.target_dist {
                        price(self.p.is_target_rep[s], true)
                    } else {
                        price(self.p.is_target_rep[s], false)
                            + match st.older_target(dist) {
                                Some(k) => {
                                    price(self.p.is_target_old[s], true)
                                        + self.p.target_old_index.price(k)
                                }
                                None if st.older_targets[0] != 0 => {
                                    price(self.p.is_target_old[s], false)
                                        + self.p.target_dist.cached_price(
                                            dist as u64 - 1,
                                            &self.target_dist_prices,
                                            self.epoch,
                                        )
                                }
                                None => self.p.target_dist.cached_price(
                                    dist as u64 - 1,
                                    &self.target_dist_prices,
                                    self.epoch,
                                ),
                            }
                    };
            }
        }
        total
    }

    /// The length coder a copy from `copy` uses, and the shortest length it codes (as 0).
    #[inline]
    pub(crate) fn len_coder(st: &State, copy: Src) -> (usize, usize) {
        match copy {
            Src::Rep(0) => (0, 1),
            Src::Rep(_) => (1, 1),
            Src::Base(_) => (2, MIN_BASE_COPY),
            Src::Target(dist) if st.repeats_target(dist) => (4, 1),
            Src::Target(_) => (3, MIN_TARGET_COPY),
        }
    }

    fn len_coder_ref(&self, coder: usize) -> &NumCoder {
        if coder == 4 {
            &self.p.len_target_rep
        } else {
            &self.p.len[coder]
        }
    }

    /// Price of a copy length.
    #[cfg(feature = "research")]
    pub(crate) fn len_price(&self, st: &State, copy: Src, len: usize) -> u32 {
        let (coder, min) = Self::len_coder(st, copy);
        self.coded_len_price(coder, len - min)
    }

    /// Price of length value `value` in length coder `coder`.
    #[inline]
    pub(crate) fn coded_len_price(&self, coder: usize, value: usize) -> u32 {
        if value >= LEN_CACHE {
            return self.len_coder_ref(coder).price(value as u64);
        }
        let slot = &self.len_cache[coder][value];
        let (cached, epoch) = slot.get();
        if epoch == self.epoch {
            return cached;
        }
        let fresh = self.len_coder_ref(coder).price(value as u64);
        slot.set((fresh, self.epoch));
        fresh
    }

    /// Prices of the length values below `count` (at most `LEN_CACHE`) in coder `coder`.
    #[inline]
    pub(crate) fn len_prices(&mut self, coder: usize, count: usize) -> &[u32] {
        let (epoch, valid) = self.len_rows_valid[coder];
        let from = if epoch == self.epoch { valid } else { 0 };
        if from < count {
            for value in from..count {
                self.len_rows[coder][value] = self.coded_len_price(coder, value);
            }
            self.len_rows_valid[coder] = (self.epoch, count);
        }
        &self.len_rows[coder][..count]
    }
}

const LEN_CACHE: usize = 64;
const EPOCH_COPIES: u32 = 1;

const SAMPLE_CHUNK: usize = 1024;
const SAMPLE_CHUNKS: usize = 4;

/// Up to `SAMPLE_CHUNKS` evenly spaced chunks of the base, enough to estimate byte statistics.
fn base_sample(base: &[u8]) -> impl Iterator<Item = &[u8]> + Clone {
    let whole = base.len() <= SAMPLE_CHUNK * SAMPLE_CHUNKS;
    let step = if whole {
        base.len().max(1)
    } else {
        base.len() / SAMPLE_CHUNKS
    };
    let len = if whole { base.len() } else { SAMPLE_CHUNK };
    base.chunks(step).map(move |c| &c[..len.min(c.len())])
}

/// Context of the adaptive literal model: the byte before position `i` and in the high byte
/// the one before that (0 before the start).
#[inline]
pub(crate) fn lit_pair(data: &[u8], i: usize) -> u16 {
    let before = if i == 0 { 0 } else { data[i - 1] };
    let earlier = if i < 2 { 0 } else { data[i - 2] };
    u16::from(earlier) << 8 | u16::from(before)
}

/// The byte two before a position, from its [`lit_pair`].
#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) const fn earlier_byte(ctx: u16) -> u8 {
    (ctx >> 8) as u8
}

/// Literal context: the byte before position `i`, and the class of the byte before that.
/// The fast layout uses both; the adaptive literal coder only the byte before.
#[inline]
pub(crate) fn lit_context(data: &[u8], i: usize) -> u16 {
    let before = if i == 0 { 0 } else { data[i - 1] };
    let earlier = if i < 2 { 0 } else { data[i - 2] };
    (earlier_class(earlier) << 8) | u16::from(before)
}

/// Classes of the byte two before a literal, in its context.
pub(crate) const EARLIER_CLASSES: usize = 5;

/// Class of the byte two before a literal: letter, space or tab, other, newline, digit.
#[inline]
pub(crate) const fn earlier_class(b: u8) -> u16 {
    EARLIER_CLASS[b as usize]
}

/// [`earlier_class`] of every byte: a lookup, as branches on text bytes are mispredicted.
const EARLIER_CLASS: [u16; 256] = {
    let mut classes = [2; 256];
    let mut b = 0;
    while b < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let byte = b as u8;
        classes[b] = match byte {
            b'a'..=b'z' | b'A'..=b'Z' => 0,
            b' ' | b'\t' => 1,
            b'\n' => 3,
            b'0'..=b'9' => 4,
            _ => 2,
        };
        b += 1;
    }
    classes
};

/// The byte before a position, from its literal context.
#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) const fn before_byte(ctx: u16) -> u8 {
    ctx as u8
}

fn output_capacity(base: &[u8], stream: &[u8], new_len: usize) -> usize {
    new_len.min(
        base.len()
            .saturating_add(stream.len() << 6)
            .saturating_add(1 << 16),
    )
}

/// Appends the `len` bytes copy `src` names, checking every bound.
#[inline]
pub(crate) fn copy_into(
    out: &mut Vec<u8>,
    base: &[u8],
    st: &State,
    src: Src,
    len: usize,
) -> Result<(), Error> {
    if let Src::Target(dist) = src {
        if dist == 0 || dist > out.len() {
            return Err(Error::Corrupt);
        }
        let start = out.len() - dist;
        if dist >= len {
            out.extend_from_within(start..start + len);
        } else {
            for i in 0..len {
                let byte = out[start + i];
                out.push(byte);
            }
        }
        return Ok(());
    }
    let offset = st.base_offset(src).ok_or(Error::Corrupt)?;
    let source = offset
        .checked_add(len)
        .and_then(|end| base.get(offset..end))
        .ok_or(Error::Corrupt)?;
    // Short copies move a fixed 16 bytes, without a call, and drop the excess.
    if len <= SHORT_COPY
        && let Some(chunk) = base.get(offset..offset + SHORT_COPY)
    {
        let at = out.len();
        out.extend_from_slice(chunk);
        out.truncate(at + len);
    } else {
        out.extend_from_slice(source);
    }
    Ok(())
}

/// Copies up to this long are made as one fixed-size move.
const SHORT_COPY: usize = 16;

/// Decodes one copy (its `is_copy` decision already made) and appends its bytes.
fn decode_copy(
    dec: &mut Decoder<'_>,
    model: &mut Model,
    st: &mut State,
    base: &[u8],
    out: &mut Vec<u8>,
    new_len: usize,
) -> Result<Option<usize>, Error> {
    let s = st.ctx();
    let last = st.last();
    let remaining = (new_len - out.len()) as u64;
    let p = &mut model.p;
    let (copy, len) = if dec.bit(&mut p.is_rep0[s]) {
        (Src::Rep(0), p.len[0].decode(dec) + 1)
    } else if dec.bit(&mut p.is_rep[s]) {
        let i = p.rep_index[last].decode(dec) + 1;
        if i == DIAGONAL && st.diagonal().is_none() {
            return Err(Error::Corrupt);
        }
        (Src::Rep(i), p.len[1].decode(dec) + 1)
    } else if dec.bit(&mut p.is_target[s]) {
        let dist = if TARGET_REP && dec.bit(&mut p.is_target_rep[s]) {
            st.target_dist as u64
        } else if st.older_targets[0] != 0 && dec.bit(&mut p.is_target_old[s]) {
            let k = p.target_old_index.decode(dec);
            match st.older_targets.get(k) {
                Some(&d) if d != 0 => u64::from(d),
                _ => return Err(Error::Corrupt),
            }
        } else {
            p.target_dist.decode(dec) + 1
        };
        #[allow(clippy::cast_possible_truncation)]
        let len = if st.repeats_target(dist as usize) {
            p.len_target_rep.decode(dec).saturating_add(1)
        } else {
            p.len[3].decode(dec).saturating_add(MIN_TARGET_COPY as u64)
        };
        if dist == 0 || dist > out.len() as u64 || len > remaining {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::cast_possible_truncation)]
        let (dist, len) = (dist as usize, len as usize);
        let start = out.len() - dist;
        if dist >= len {
            out.extend_from_within(start..start + len);
        } else {
            for i in 0..len {
                let byte = out[start + i];
                out.push(byte);
            }
        }
        st.apply(Src::Target(dist), len);
        model.after_copy();
        return Ok(None);
    } else if let Some(repeat) = st.repeat_delta()
        && dec.bit(&mut p.is_delta_rep[s])
    {
        let len = p.len[2].decode(dec).saturating_add(MIN_BASE_COPY as u64);
        (Src::Base(repeat), len)
    } else {
        let back = dec.bit(&mut p.sign[usize::from(last == Class::Lit as usize)]);
        let dist = p.base_dist.decode(dec).saturating_add(1);
        let cursor = st.reps[0] as u64;
        let offset = if back {
            cursor.checked_sub(dist).ok_or(Error::Corrupt)?
        } else {
            cursor.saturating_add(dist)
        };
        let len = p.len[2].decode(dec).saturating_add(MIN_BASE_COPY as u64);
        #[allow(clippy::cast_possible_truncation)]
        (Src::Base(offset.min(u64::MAX >> 1) as usize), len)
    };
    if len > remaining {
        return Err(Error::Corrupt);
    }
    #[allow(clippy::cast_possible_truncation)]
    let len = len as usize;
    let offset = st.base_offset(copy).ok_or(Error::Corrupt)?;
    let source = offset
        .checked_add(len)
        .and_then(|end| base.get(offset..end))
        .ok_or(Error::Corrupt)?;
    out.extend_from_slice(source);
    st.apply(copy, len);
    model.after_copy();
    Ok(Some(offset))
}

/// Decodes a delta whose literals are coded inline with the operations.
pub(crate) fn decode(
    base: &[u8],
    stream: &[u8],
    new_len: usize,
    cursor: usize,
) -> Result<Vec<u8>, Error> {
    decode_inline(base, stream, new_len, cursor, None, InlineModels::PLAIN)
}

/// Decodes inline-coded operations whose base copies are approximate if `approx` is given,
/// with the models `models` says.
fn decode_inline(
    base: &[u8],
    stream: &[u8],
    new_len: usize,
    cursor: usize,
    mut approx: Option<crate::approx::Approx>,
    models: InlineModels,
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(output_capacity(base, stream, new_len));
    let mut dec = Decoder::new(stream);
    let mut model = Model::new();
    model.set_up(models);
    let mut st = State::at(cursor);
    while out.len() < new_len {
        if dec.overrun() {
            return Err(Error::Truncated);
        }
        let before = out.last().copied().unwrap_or(0);
        // The byte two back only matters to binary contexts.
        let ctx = if models.binary {
            lit_pair(&out, out.len())
        } else {
            u16::from(before)
        };
        if dec.bit(model.p.copy_flag(st.ctx(), ctx)) {
            let at = out.len();
            let offset = decode_copy(&mut dec, &mut model, &mut st, base, &mut out, new_len)?;
            if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                approx.decode(&mut dec, base, offset, &mut out, at)?;
            }
        } else {
            model.seed_literals(base);
            let matched = st.match_byte(base, &out);
            let byte = if model.lit.mixes() {
                let earlier = out.len().checked_sub(2).map_or(0, |i| out[i]);
                model.lit.decode_mixed(&mut dec, before, earlier, matched)
            } else {
                model.lit.decode(&mut dec, before, matched)
            };
            out.push(byte);
            st.push_literal();
        }
    }
    Ok(out)
}

/// Models of an inline-coded stream beyond the plain ones, named by the literal count of the
/// separated layout's inline modes (bit 0 `mixed`, bit 1 `binary`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InlineModels {
    /// Literals mix in the second model of binary literals ([`LitCoder::mix_binary`]).
    pub(crate) mixed: bool,
    /// Copy flags are in the contexts of binary data ([`binary_flag_class`]).
    pub(crate) binary: bool,
}

impl InlineModels {
    pub(crate) const PLAIN: Self = Self {
        mixed: false,
        binary: false,
    };

    pub(crate) const fn bits(self) -> u64 {
        self.mixed as u64 | (self.binary as u64) << 1
    }

    const fn from_bits(bits: usize) -> Option<Self> {
        if bits > 3 {
            return None;
        }
        Some(Self {
            mixed: bits & 1 == 1,
            binary: bits & 2 == 2,
        })
    }

    /// Whether these are only the plain models.
    pub(crate) const fn plain(self) -> bool {
        !self.mixed && !self.binary
    }
}

/// How the separated layout stores its literals and copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiteralMode {
    /// The literal bytes themselves.
    Raw = 0,
    /// Each literal minus the base byte on the diagonal of the last copy.
    Diffs = 1,
    /// Raw literals, and base copies may be approximate (`approx.rs`).
    Approximate = 2,
    /// As `Approximate`, with change flags also looking at the base byte after.
    ApproximateAhead = 3,
    /// As `Approximate`, with change flags and differences also predicted from the previous
    /// cluster of changes (records of a fixed layout, such as archive headers).
    ApproximateClusters = 4,
    /// Approximate copies as in `Approximate`, with the literals coded inline as in the
    /// inline layout (none in the separate stream).
    InlineApproximate = 5,
    /// The same with `ApproximateAhead`'s flags.
    InlineApproximateAhead = 6,
    /// The inline layout, behind this header for its literal count, which says (as for the
    /// other inline modes) whether literals mix in the second model of binary literals.
    Inline = 7,
}

/// Bits of the separated layout's header that hold the literal mode.
pub(crate) const MODE_BITS: u32 = 3;

impl LiteralMode {
    fn from_bits(bits: u64) -> Result<Self, Error> {
        match bits {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Diffs),
            2 => Ok(Self::Approximate),
            3 => Ok(Self::ApproximateAhead),
            4 => Ok(Self::ApproximateClusters),
            5 => Ok(Self::InlineApproximate),
            6 => Ok(Self::InlineApproximateAhead),
            7 => Ok(Self::Inline),
            _ => Err(Error::Corrupt),
        }
    }

    /// Whether literals are coded inline with the operations.
    pub(crate) fn inline(self) -> bool {
        matches!(
            self,
            Self::InlineApproximate | Self::InlineApproximateAhead | Self::Inline
        )
    }

    /// For approximate copies, the model that codes their differences.
    pub(crate) fn approximate(self) -> Option<crate::approx::Approx> {
        use crate::approx::Approx;
        match self {
            Self::Approximate | Self::InlineApproximate => Some(Approx::new(false, false)),
            Self::ApproximateAhead | Self::InlineApproximateAhead => Some(Approx::new(true, false)),
            Self::ApproximateClusters => Some(Approx::new(false, true)),
            Self::Raw | Self::Diffs | Self::Inline => None,
        }
    }
}

/// Decodes a delta whose literals are a separate block-coded stream: the operations only
/// say how many of them come before each copy.
pub(crate) fn decode_separated(
    base: &[u8],
    data: &[u8],
    new_len: usize,
    cursor: usize,
) -> Result<Vec<u8>, Error> {
    let (header, used) = crate::read_varint(data)?;
    let mode = LiteralMode::from_bits(header & ((1 << MODE_BITS) - 1))?;
    let count = usize::try_from(header >> MODE_BITS).map_err(|_| Error::Corrupt)?;
    if count > new_len {
        return Err(Error::Corrupt);
    }
    if mode.inline() {
        // Inline modes code no separate literals; their count says which models they use.
        let models = InlineModels::from_bits(count).ok_or(Error::Corrupt)?;
        return decode_inline(
            base,
            &data[used..],
            new_len,
            cursor,
            mode.approximate(),
            models,
        );
    }
    let mut pos = used;
    let literals = crate::rans::decode(data, &mut pos, count)?;
    let stream = &data[pos..];
    let mut out = Vec::with_capacity(output_capacity(base, stream, new_len));
    let mut dec = Decoder::new(stream);
    let mut model = Model::new();
    let mut st = State::at(cursor);
    let mut approx = mode.approximate();
    let mut next = 0usize;
    while out.len() < new_len {
        if dec.overrun() {
            return Err(Error::Truncated);
        }
        let run = model.p.lit_run[st.last()].decode(&mut dec);
        let run = usize::try_from(run).map_err(|_| Error::Corrupt)?;
        let run_end = next.checked_add(run).ok_or(Error::Corrupt)?;
        let lits = literals.get(next..run_end).ok_or(Error::Corrupt)?;
        if out.len() + run > new_len {
            return Err(Error::Corrupt);
        }
        if mode == LiteralMode::Diffs {
            let from = st.diagonal_start();
            out.extend(lits.iter().enumerate().map(|(k, &d)| {
                d.wrapping_add(base.get(from.wrapping_add(k)).copied().unwrap_or(0))
            }));
        } else {
            out.extend_from_slice(lits);
        }
        next = run_end;
        if run > 0 {
            st.push_literals(run);
        }
        if out.len() == new_len {
            break;
        }
        let at = out.len();
        let offset = decode_copy(&mut dec, &mut model, &mut st, base, &mut out, new_len)?;
        if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
            approx.decode(&mut dec, base, offset, &mut out, at)?;
        }
    }
    if next != literals.len() {
        return Err(Error::Corrupt);
    }
    Ok(out)
}
