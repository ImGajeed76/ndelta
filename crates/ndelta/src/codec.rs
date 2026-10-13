//! Operation model: how literals and copies are turned into bits.
//!
//! The base is consumed through a cursor. Most edits continue right where the last
//! base copy ended, so a copy at the cursor (`Rep(0)`) is the cheapest operation,
//! jumps back to recently used cursors come next, and fresh base offsets are coded
//! as a signed distance from the cursor rather than as absolute positions.

use crate::model::{BitTree, LitCoder, NumCoder};
use crate::rc::{Decoder, Encoder, Prob, price};
use crate::Error;
use std::cell::Cell;
use std::sync::OnceLock;

/// Update count the trained priors start with, so they still adapt quickly.
const PRIOR_COUNT: u16 = 2;

pub(crate) const REPS: usize = 4;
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    state: usize,
    pub(crate) reps: [usize; REPS],
    target_dist: usize,
}

impl State {
    pub(crate) const fn new() -> Self {
        Self {
            state: 0,
            reps: [0; REPS],
            target_dist: 0,
        }
    }

    fn push(&mut self, class: Class) {
        self.state = (self.state % CLASSES) * CLASSES + class as usize;
    }

    /// Whether a copy is long or close enough to become the new alignment cursor.
    /// Short copies from elsewhere borrow a phrase without losing the alignment.
    fn anchors(&self, offset: usize, len: usize) -> bool {
        len >= ANCHOR_LEN || offset.abs_diff(self.reps[0]) <= ANCHOR_NEAR
    }

    pub(crate) fn push_literal(&mut self) {
        self.push(Class::Lit);
    }

    fn last(&self) -> usize {
        self.state % CLASSES
    }

    /// The byte a literal right after a copy is predicted to resemble: the one the copy
    /// would have continued with. `history` is the output so far.
    #[inline]
    pub(crate) fn match_byte(&self, base: &[u8], history: &[u8]) -> Option<u8> {
        match self.last() {
            l if l == Class::Lit as usize => None,
            l if l == Class::Target as usize => {
                let _ = history;
                None
            }
            _ => base.get(self.reps[0]).copied(),
        }
    }

    /// The cheapest equivalent way to name a base copy in this state.
    #[inline]
    pub(crate) fn canonical(&self, src: Src) -> Src {
        match src {
            Src::Base(offset) => self
                .reps
                .iter()
                .position(|&r| r == offset)
                .map_or(src, Src::Rep),
            _ => src,
        }
    }

    /// Base offset a copy reads from.
    pub(crate) fn base_offset(&self, copy: Src) -> Option<usize> {
        match copy {
            Src::Rep(i) => Some(self.reps[i]),
            Src::Base(offset) => Some(offset),
            Src::Target(_) => None,
        }
    }

    pub(crate) fn apply(&mut self, copy: Src, len: usize) {
        match copy {
            Src::Rep(0) => {
                self.reps[0] += len;
                self.push(Class::Rep0);
            }
            Src::Rep(i) => {
                let cursor = self.reps[i] + len;
                if self.anchors(self.reps[i], len) {
                    self.reps.copy_within(0..i, 1);
                    self.reps[0] = cursor;
                } else {
                    self.reps.copy_within(1..i, 2);
                    self.reps[1] = cursor;
                }
                self.push(Class::Rep);
            }
            Src::Base(offset) => {
                if self.anchors(offset, len) {
                    self.reps.copy_within(0..REPS - 1, 1);
                    self.reps[0] = offset + len;
                } else {
                    self.reps.copy_within(1..REPS - 1, 2);
                    self.reps[1] = offset + len;
                }
                self.push(Class::Base);
            }
            Src::Target(dist) => {
                self.target_dist = dist;
                self.push(Class::Target);
            }
        }
    }
}

/// Every adaptive probability outside the literal model.
#[derive(Clone, Debug)]
struct OpProbs {
    is_copy: [Prob; STATES],
    is_rep0: [Prob; STATES],
    is_rep: [Prob; STATES],
    is_target: [Prob; STATES],
    rep_index: [BitTree<4>; CLASSES],
    sign: [Prob; 2],
    base_dist: NumCoder,
    target_dist: NumCoder,
    len: [NumCoder; 4],
}

impl OpProbs {
    fn cold() -> Self {
        Self {
            is_copy: [0; STATES],
            is_rep0: [0; STATES],
            is_rep: [0; STATES],
            is_target: [0; STATES],
            rep_index: std::array::from_fn(|_| BitTree::new()),
            sign: [0; 2],
            base_dist: NumCoder::new(),
            target_dist: NumCoder::new(),
            len: std::array::from_fn(|_| NumCoder::new()),
        }
    }

    /// Calls `f` on every probability, in a fixed order.
    fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        for table in [&mut self.is_copy, &mut self.is_rep0, &mut self.is_rep, &mut self.is_target] {
            table.iter_mut().for_each(&mut *f);
        }
        for tree in &mut self.rep_index {
            tree.visit(f);
        }
        self.sign.iter_mut().for_each(&mut *f);
        self.base_dist.visit(f);
        self.target_dist.visit(f);
        for coder in &mut self.len {
            coder.visit(f);
        }
    }

    /// The probabilities the trained priors start from.
    fn trained() -> &'static Self {
        static TRAINED: OnceLock<OpProbs> = OnceLock::new();
        TRAINED.get_or_init(|| {
            let mut probs = Self::cold();
            let mut i = 0;
            probs.visit(&mut |p| {
                if let Some(&prior) = crate::priors::PRIORS.get(i)
                    && prior != 0
                {
                    *p = crate::rc::make_prob(prior, PRIOR_COUNT);
                }
                i += 1;
            });
            probs
        })
    }
}

#[derive(Debug)]
pub(crate) struct Model {
    p: OpProbs,
    lit: LitCoder,
    len_cache: [[Cell<(u32, u32)>; LEN_CACHE]; 4],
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
            epoch: 0,
            copies: 0,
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

    pub(crate) fn encode_literal(&mut self, enc: &mut Encoder, st: &mut State, ctx: u8, byte: u8, matched: Option<u8>) {
        enc.bit(&mut self.p.is_copy[st.state], false);
        self.lit.encode(enc, ctx, byte, matched);
        st.push(Class::Lit);
    }

    /// Allocates the literal table for context `ctx` ahead of pricing it.
    pub(crate) fn prepare_literal(&mut self, ctx: u8) {
        self.lit.prepare(ctx);
    }

    pub(crate) fn literal_price(&self, st: &State, ctx: u8, byte: u8, matched: Option<u8>) -> u32 {
        price(self.p.is_copy[st.state], false) + self.lit.price(ctx, byte, matched)
    }

    pub(crate) fn encode_copy(&mut self, enc: &mut Encoder, st: &mut State, copy: Src, len: usize) {
        let s = st.state;
        let last = st.last();
        enc.bit(&mut self.p.is_copy[s], true);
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
                let cursor = st.reps[0];
                let back = offset < cursor;
                enc.bit(&mut self.p.sign[usize::from(last == Class::Lit as usize)], back);
                let dist = if back { cursor - offset } else { offset - cursor };
                self.p.base_dist.encode(enc, dist as u64 - 1);
                self.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
            }
            Src::Target(dist) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], false);
                enc.bit(&mut self.p.is_target[s], true);
                self.p.target_dist.encode(enc, dist as u64 - 1);
                self.p.len[3].encode(enc, (len - MIN_TARGET_COPY) as u64);
            }
        }
        st.apply(copy, len);
        self.copies += 1;
        if self.copies.is_multiple_of(EPOCH_COPIES) {
            self.epoch += 1;
        }
    }

    /// Price split into (flags, distance, length) for research statistics.
    #[cfg(feature = "research")]
    pub(crate) fn copy_price_parts(&self, st: &State, copy: Src, len: usize) -> [u32; 3] {
        let (dist, length) = match copy {
            Src::Rep(0) => (0, self.p.len[0].price(len as u64 - 1)),
            Src::Rep(i) => (self.p.rep_index[st.last()].price(i - 1), self.p.len[1].price(len as u64 - 1)),
            Src::Base(offset) => {
                let d = offset.abs_diff(st.reps[0]);
                (
                    price(self.p.sign[usize::from(st.last() == Class::Lit as usize)], offset < st.reps[0])
                        + self.p.base_dist.price(d as u64 - 1),
                    self.p.len[2].price((len - MIN_BASE_COPY) as u64),
                )
            }
            Src::Target(d) => (self.p.target_dist.price(d as u64 - 1), self.p.len[3].price((len - MIN_TARGET_COPY) as u64)),
        };
        [self.copy_price(st, copy, len) - dist - length, dist, length]
    }

    pub(crate) fn copy_price(&self, st: &State, copy: Src, len: usize) -> u32 {
        self.src_price(st, copy) + self.len_price(copy, len)
    }

    /// Price of announcing a copy and its source, without the length.
    pub(crate) fn src_price(&self, st: &State, copy: Src) -> u32 {
        let s = st.state;
        let last = st.last();
        let mut total = price(self.p.is_copy[s], true);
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
                let dist = if back { cursor - offset } else { offset - cursor };
                total += price(self.p.is_rep0[s], false)
                    + price(self.p.is_rep[s], false)
                    + price(self.p.is_target[s], false)
                    + price(self.p.sign[usize::from(last == Class::Lit as usize)], back)
                    + self.p.base_dist.price(dist as u64 - 1);
            }
            Src::Target(dist) => {
                total += price(self.p.is_rep0[s], false)
                    + price(self.p.is_rep[s], false)
                    + price(self.p.is_target[s], true)
                    + self.p.target_dist.price(dist as u64 - 1);
            }
        }
        total
    }

    /// Price of a copy length, cached for short lengths and refreshed as the model adapts.
    #[inline]
    pub(crate) fn len_price(&self, copy: Src, len: usize) -> u32 {
        let (coder, value) = match copy {
            Src::Rep(0) => (0, len - 1),
            Src::Rep(_) => (1, len - 1),
            Src::Base(_) => (2, len - MIN_BASE_COPY),
            Src::Target(_) => (3, len - MIN_TARGET_COPY),
        };
        if value >= LEN_CACHE {
            return self.p.len[coder].price(value as u64);
        }
        let slot = &self.len_cache[coder][value];
        let (cached, epoch) = slot.get();
        if epoch == self.epoch {
            return cached;
        }
        let fresh = self.p.len[coder].price(value as u64);
        slot.set((fresh, self.epoch));
        fresh
    }
}

const LEN_CACHE: usize = 64;
const EPOCH_COPIES: u32 = 1;

const SAMPLE_CHUNK: usize = 4096;
const SAMPLE_CHUNKS: usize = 4;

/// Up to `SAMPLE_CHUNKS` evenly spaced chunks of the base, enough to estimate byte statistics.
fn base_sample(base: &[u8]) -> impl Iterator<Item = &[u8]> + Clone {
    let whole = base.len() <= SAMPLE_CHUNK * SAMPLE_CHUNKS;
    let step = if whole { base.len().max(1) } else { base.len() / SAMPLE_CHUNKS };
    let len = if whole { base.len() } else { SAMPLE_CHUNK };
    base.chunks(step).map(move |c| &c[..len.min(c.len())])
}

/// Literal context: the byte before position `i`.
#[inline]
pub(crate) fn lit_context(data: &[u8], i: usize) -> u8 {
    if i == 0 { 0 } else { data[i - 1] }
}

pub(crate) fn decode(base: &[u8], stream: &[u8], new_len: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(new_len.min(base.len().saturating_add(stream.len() << 6).saturating_add(1 << 16)));
    let mut dec = Decoder::new(stream);
    let mut model = Model::new();
    let mut st = State::new();
    while out.len() < new_len {
        if dec.overrun() {
            return Err(Error::Truncated);
        }
        let s = st.state;
        let last = st.last();
        if !dec.bit(&mut model.p.is_copy[s]) {
            model.seed_literals(base);
            let ctx = lit_context(&out, out.len());
            let matched = st.match_byte(base, &out);
            out.push(model.lit.decode(&mut dec, ctx, matched));
            #[cfg(feature = "research")]
            if std::env::var_os("NDTRACE").is_some() {
                eprintln!("D{} lit {:?}", out.len() - 1, char::from(out[out.len() - 1]));
            }
            st.push(Class::Lit);
            continue;
        }
        let remaining = (new_len - out.len()) as u64;
        let (copy, len) = if dec.bit(&mut model.p.is_rep0[s]) {
            (Src::Rep(0), model.p.len[0].decode(&mut dec) + 1)
        } else if dec.bit(&mut model.p.is_rep[s]) {
            let i = model.p.rep_index[last].decode(&mut dec) + 1;
            if i >= REPS {
                return Err(Error::Corrupt);
            }
            (Src::Rep(i), model.p.len[1].decode(&mut dec) + 1)
        } else if dec.bit(&mut model.p.is_target[s]) {
            let dist = model.p.target_dist.decode(&mut dec) + 1;
            let len = model.p.len[3].decode(&mut dec).saturating_add(MIN_TARGET_COPY as u64);
            if dist > out.len() as u64 || len > remaining {
                return Err(Error::Corrupt);
            }
            #[allow(clippy::cast_possible_truncation)]
            let (dist, len) = (dist as usize, len as usize);
            #[cfg(feature = "research")]
            if std::env::var_os("NDTRACE").is_some() {
                eprintln!("D{} copy Target({dist}) len {len} reps {:?}", out.len(), st.reps);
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
            st.apply(Src::Target(dist), len);
            continue;
        } else {
            let back = dec.bit(&mut model.p.sign[usize::from(last == Class::Lit as usize)]);
            let dist = model.p.base_dist.decode(&mut dec).saturating_add(1);
            let cursor = st.reps[0] as u64;
            let offset = if back {
                cursor.checked_sub(dist).ok_or(Error::Corrupt)?
            } else {
                cursor.saturating_add(dist)
            };
            let len = model.p.len[2].decode(&mut dec).saturating_add(MIN_BASE_COPY as u64);
            #[allow(clippy::cast_possible_truncation)]
            (Src::Base(offset.min(u64::MAX >> 1) as usize), len)
        };
        #[cfg(feature = "research")]
        if std::env::var_os("NDTRACE").is_some() {
            eprintln!("D{} copy {copy:?} len {len} reps {:?}", out.len(), st.reps);
        }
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
    }
    Ok(out)
}
