//! Operation model: how literals and copies are turned into bits.
//!
//! The base is consumed through a cursor. Most edits continue right where the last
//! base copy ended, so a copy at the cursor (`Rep(0)`) is the cheapest operation,
//! jumps back to recently used cursors come next, and fresh base offsets are coded
//! as a signed distance from the cursor rather than as absolute positions.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::prelude::*;

use crate::Error;
use crate::model::{BitTree, LitCoder, NumCoder, NumPrices};
use crate::rc::{Decoder, Encoder, Prob, price};
use crate::soft::{Candidates, Soft};
use core::cell::Cell;
use core::mem::MaybeUninit;
use crate::sync::Once as OnceLock;

mod decode;
// The parts above, split by topic: their items are used here and by each other as in one file.
#[allow(clippy::wildcard_imports)]
pub(crate) use self::{decode::*};

/// Update count the trained priors start with, so they still adapt quickly.
const PRIOR_COUNT: u16 = 2;

pub(crate) const REPS: usize = 4;
/// Whether a target copy may repeat the previous target distance with a single flag.
const TARGET_REP: bool = true;
/// How many target distances before the last one a target copy may name by index.
pub(crate) const OLDER_TARGETS: usize = 3;
/// How far from one of the recent target distances a target copy may be coded as that
/// distance and the difference (rows of a table each one record further back).
pub(crate) const NEAR_TARGET: usize = 16;
/// Only target distances this far back have near ones: shorter ones cost as little coded
/// in full (iptv logos CSV +0.7% with all).
pub(crate) const NEAR_MIN_DIST: usize = 1024;
/// Probability (of 4096) that a fresh target distance is not near a recent one, to start with.
const NEAR_PRIOR: u16 = 3900;
/// Probability (of 4096) that a base copy's length is not the predicted one, to start with.
const PREDICT_PRIOR: u16 = 3800;
/// Prior (of a zero) of the flag that a base-sourced copy runs to the end of the stream.
const REST_PRIOR: u16 = 4064;
/// That flag is coded where at least this much of the stream is left (shorter copies to the
/// end cost little as lengths).
const REST_MIN: usize = 16;
/// Probability (of 4096) that a target copy does not start where the last one did, to start
/// with.
const AGAIN_PRIOR: u16 = 3950;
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

/// Target distances from this on name dictionary words ([`crate::dict`]),
/// `WORD_MARK + rank * 16 + form`: only between the parse and the codings that take them. Above
/// any distance real data can have: on 32-bit targets the top 256 MiB of the address space
/// (a distance there needs 3.75 GB of new data; ranks are 16-bit, so the marks end below
/// `0xf010_0000`).
#[cfg(target_pointer_width = "64")]
pub(crate) const WORD_MARK: usize = 1 << 48;
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const WORD_MARK: usize = 0xf000_0000;

/// The rank and form of a dictionary word.
#[inline]
pub(crate) const fn word_ref(src: Src) -> Option<(u32, u8)> {
    match src {
        #[allow(clippy::cast_possible_truncation)]
        Src::Target(d) if d >= WORD_MARK => Some((((d - WORD_MARK) >> 4) as u32, ((d - WORD_MARK) & 15) as u8)),
        _ => None,
    }
}

/// The source of a reference to the word of rank `rank` in form `form`.
pub(crate) const fn word_src(rank: u32, form: u8) -> Src {
    Src::Target(WORD_MARK + ((rank as usize) << 4) + form as usize)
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
pub(crate) const BINARY_CLASS: [u8; 256] = {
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

/// `State::target_at` before the first target copy.
const NO_TARGET: usize = usize::MAX;

/// Skips of at most this many base bytes count as removed text (`State::removed`).
const REMOVED_MAX: usize = 64;
/// Bytes before the removed text that the second length prediction looks for too.
const PREDICT_CONTEXT: usize = 4;
/// Each length prediction searches at most this far into the base (the copies between the
/// places of an edit in text are shorter).
const PREDICT_WINDOW: usize = 64 << 10;

/// A length prediction ([`Model::predictions`]): the copy runs from `offset` to where the
/// key `base[key_at.0..key_at.1]` next occurs in `base[from..to]`, plus the `context` bytes
/// before the removed text it holds.
#[derive(Clone, Copy, Debug)]
struct Prediction {
    key_at: (usize, usize),
    from: usize,
    to: usize,
    offset: usize,
    context: usize,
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
    /// The position in the stream modulo 4 (ARM64 instructions).
    phase: u8,
    /// The base bytes the last base copy skipped after the one before it (start, length; 0:
    /// none): what an edit removed, which the same edit elsewhere removes again.
    removed: (usize, usize),
    /// Bytes of output so far, and where the last target copy started (`NO_TARGET`: none):
    /// what an edit inserted, which the same edit elsewhere inserts again.
    pos: usize,
    target_at: usize,
    /// The last operation was a dictionary word.
    after_word: bool,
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
            phase: 0,
            removed: (0, 0),
            pos: 0,
            target_at: NO_TARGET,
            after_word: false,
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

    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn push_literals(&mut self, count: usize) {
        self.pos += count;
        self.phase = self.phase.wrapping_add(count as u8) & 3;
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
        self.match_byte_by(base, |dist| history.len().checked_sub(dist).map(|p| history[p]))
    }

    /// [`State::match_byte`] with the history's byte `dist` back from `back`.
    #[inline(always)]
    pub(crate) fn match_byte_by(&self, base: &[u8], back: impl FnOnce(usize) -> Option<u8>) -> Option<u8> {
        if self.after_word {
            return None;
        }
        match self.last() {
            l if l == Class::Lit as usize => None,
            l if l == Class::Target as usize => back(self.target_dist),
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
    /// What a base copy from `offset` removed (see `State::removed`): the bytes it skips after
    /// the last base copy, if at most `REMOVED_MAX`, else what the last such copy removed.
    fn removed_for(&self, offset: usize) -> Option<(usize, usize)> {
        let skip = offset.wrapping_sub(self.last_end);
        if offset > self.last_end && skip <= REMOVED_MAX {
            Some((self.last_end, skip))
        } else {
            (self.removed.1 > 0).then_some(self.removed)
        }
    }

    /// The target distance back to where the last target copy started, if it is not the last
    /// target distance itself: the text the last such copy inserted, inserted again.
    fn target_again(&self) -> Option<usize> {
        (self.target_at != NO_TARGET)
            .then(|| self.pos - self.target_at)
            .filter(|&d| d != self.target_dist)
    }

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

    /// The recent target distance of at least [`NEAR_MIN_DIST`] closest to `dist`, within
    /// [`NEAR_TARGET`] (but not equal):
    /// its index (the last one, then the older ones), the difference's size less one, and
    /// whether `dist` is below it.
    pub(crate) fn near_target(&self, dist: usize) -> Option<(usize, usize, bool)> {
        let recent = [
            self.target_dist,
            self.older_targets[0] as usize,
            self.older_targets[1] as usize,
            self.older_targets[2] as usize,
        ];
        let mut best: Option<(usize, usize, bool)> = None;
        for (k, &r) in recent.iter().enumerate() {
            let gap = r.abs_diff(dist);
            if r >= NEAR_MIN_DIST && gap != 0 && gap <= NEAR_TARGET && best.is_none_or(|b| gap - 1 < b.1) {
                best = Some((k, gap - 1, dist < r));
            }
        }
        best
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

    /// The copy that goes on from where the last operation, a copy, ended: the repeat its
    /// end became, or its target distance again (none after literals).
    pub(crate) fn continuation(&self) -> Option<Src> {
        match self.kind {
            _ if self.run > 0 => None,
            0 => None,
            5 => Some(Src::Target(self.target_dist)),
            _ => self.reps.iter().position(|&r| r == self.last_end).map(Src::Rep),
        }
    }

    /// Where the last base copy ended: level 0's cursor.
    pub(crate) const fn last_end(&self) -> usize {
        self.last_end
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
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn apply(&mut self, copy: Src, len: usize) {
        if word_ref(copy).is_some() {
            self.apply_word(len);
            return;
        }
        self.after_word = false;
        if let Some(removed) = self.base_offset(copy).and_then(|o| self.removed_for(o)) {
            self.removed = removed;
        }
        if let Src::Target(_) = copy {
            self.target_at = self.pos;
        }
        self.pos += len;
        self.phase = self.phase.wrapping_add(len as u8) & 3;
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

impl State {
    /// A dictionary word of `len` bytes. The base state moves as over literals (the parse's
    /// next copy is named against that); only the operation context sees a copy.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn apply_word(&mut self, len: usize) {
        self.pos += len;
        self.phase = self.phase.wrapping_add(len as u8) & 3;
        let run = self.run + len;
        self.push(Class::Target);
        self.run = run;
        self.after_word = true;
    }
}

/// Probabilities of dictionary words, after the target flag: whether the copy is a word, its
/// rank and its form.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WordProbs {
    is_word: [Prob; STATES],
    rank: NumCoder,
    form: BitTree<16>,
}

/// Every adaptive probability outside the literal model. `Copy`: each delta's model starts
/// from a copy of the trained ones, one block copy (cloned field by field it took up to a fifth
/// of decoding a small delta).
#[derive(Clone, Copy, Debug)]
struct OpProbs {
    /// The copy flag after a letter; `is_copy_by` after the other byte classes.
    is_copy: [Prob; STATES],
    is_copy_by: [[Prob; STATES]; FLAG_CLASSES - 1],
    /// The copy flag in binary data, by [`binary_flag_class`].
    is_copy_binary: [[Prob; STATES]; BINARY_CLASSES * BINARY_CLASSES],
    /// Whether the copy flag is in the context of binary data.
    binary: bool,
    /// Whether binary literals are in the context of their place in an ARM64 instruction
    /// rather than of x86 fields: the base is ARM64 code.
    arm64: bool,
    /// Whether target distances may be coded as near recent ones ([`State::near_target`]).
    near: bool,
    is_rep0: [Prob; STATES],
    is_rep: [Prob; STATES],
    is_target: [Prob; STATES],
    is_target_rep: [Prob; STATES],
    /// Whether a target copy starts where the last one did ([`State::target_again`]).
    is_target_again: [Prob; STATES],
    is_target_old: [Prob; STATES],
    target_old_index: BitTree<4>,
    is_target_near: [Prob; STATES],
    target_near_index: BitTree<4>,
    target_near_below: Prob,
    target_near_gap: BitTree<NEAR_TARGET>,
    /// Lengths of target copies at a repeated distance, from 1.
    len_target_rep: NumCoder,
    is_delta_rep: [Prob; STATES],
    rep_index: [BitTree<4>; CLASSES],
    sign: [Prob; 2],
    base_dist: NumCoder,
    target_dist: NumCoder,
    len: [NumCoder; 4],
    lit_run: [NumCoder; CLASSES],
    /// Whether a base copy's length is the predicted one ([`Model::predicted_len`]): per
    /// prediction (without and with context), for repeat 0, other repeats, other base copies.
    len_predicted: [[Prob; 3]; 2],
    /// Whether a base-sourced copy runs to the end of the stream (its length implied): for
    /// repeat 0, other repeats, other base copies. 299 of 300 real small deltas end so.
    len_rest: [Prob; 3],
}

impl OpProbs {
    fn cold() -> Self {
        Self {
            is_copy: [0; STATES],
            is_copy_by: [[0; STATES]; FLAG_CLASSES - 1],
            is_copy_binary: [[0; STATES]; BINARY_CLASSES * BINARY_CLASSES],
            binary: false,
            arm64: false,
            near: true,
            is_rep0: [0; STATES],
            is_rep: [0; STATES],
            is_target: [0; STATES],
            is_target_rep: [0; STATES],
            is_target_again: [0; STATES],
            is_target_old: [0; STATES],
            target_old_index: BitTree::new(),
            is_target_near: [0; STATES],
            target_near_index: BitTree::new(),
            target_near_below: 0,
            target_near_gap: BitTree::new(),
            len_target_rep: NumCoder::new(),
            is_delta_rep: [0; STATES],
            rep_index: core::array::from_fn(|_| BitTree::new()),
            sign: [0; 2],
            base_dist: NumCoder::new(),
            target_dist: NumCoder::new(),
            len: core::array::from_fn(|_| NumCoder::new()),
            lit_run: core::array::from_fn(|_| NumCoder::new()),
            len_predicted: [[0; 3]; 2],
            len_rest: [0; 3],
        }
    }

    /// Calls `f` on every probability, in a fixed order, a run of them at a time (one copy of
    /// `f`'s loop, where one per run was 11 KB of the decoder; not inlined, so that `f` is
    /// not either).
    #[inline(never)]
    fn visit(&mut self, f: &mut dyn FnMut(&mut [Prob])) {
        for table in [
            &mut self.is_copy,
            &mut self.is_rep0,
            &mut self.is_rep,
            &mut self.is_target,
        ] {
            f(table);
        }
        for tree in &mut self.rep_index {
            tree.visit(f);
        }
        f(&mut self.sign);
        self.base_dist.visit(f);
        self.target_dist.visit(f);
        for coder in self.len.iter_mut().chain(&mut self.lit_run) {
            coder.visit(f);
        }
        f(&mut self.is_target_rep);
        f(&mut self.is_delta_rep);
        for table in &mut self.is_copy_by {
            f(table);
        }
        f(&mut self.is_target_old);
        self.target_old_index.visit(f);
        self.len_target_rep.visit(f);
        f(&mut self.is_target_near);
        self.target_near_index.visit(f);
        f(core::slice::from_mut(&mut self.target_near_below));
        self.target_near_gap.visit(f);
    }

    /// The copy flag in operation context `context` after the bytes `ctx` ([`lit_pair`]).
    #[inline(always)]
    fn copy_flag(&mut self, st: &State, ctx: u16) -> &mut Prob {
        let context = st.ctx();
        if self.binary {
            return &mut self.is_copy_binary[self.binary_flag_class(st, ctx)][context];
        }
        match flag_class(before_byte(ctx)) {
            0 => &mut self.is_copy[context],
            c => &mut self.is_copy_by[c - 1][context],
        }
    }

    /// The copy flag's class in binary data: by the byte before and, in ARM64 code, the place
    /// in the instruction, else the byte two before.
    #[inline]
    fn binary_flag_class(&self, st: &State, ctx: u16) -> usize {
        if self.arm64 {
            BINARY_CLASS[(ctx & 0xff) as usize] as usize * BINARY_CLASSES + usize::from(st.phase)
        } else {
            binary_flag_class(ctx)
        }
    }

    #[inline]
    fn copy_flag_ref(&self, st: &State, ctx: u16) -> &Prob {
        let context = st.ctx();
        if self.binary {
            return &self.is_copy_binary[self.binary_flag_class(st, ctx)][context];
        }
        match flag_class(before_byte(ctx)) {
            0 => &self.is_copy[context],
            c => &self.is_copy_by[c - 1][context],
        }
    }

    /// The probabilities the trained priors start from (boxed: a `OnceLock` static is not
    /// zero at start, so its value would take its 28 KB in the binary).
    fn trained() -> &'static Self {
        static TRAINED: OnceLock<Box<OpProbs>> = OnceLock::new();
        TRAINED.get_or_init(|| {
            let mut probs = Self::cold();
            let mut priors = Priors::new();
            // (The binary copy flags start from the trained flags after "other" bytes, below.)
            probs.visit(&mut |run| priors.fill(run));
            probs.is_copy_binary = [probs.is_copy_by[FLAG_CLASSES - 2]; BINARY_CLASSES * BINARY_CLASSES];
            probs.is_target_near = [crate::rc::make_prob(NEAR_PRIOR, PRIOR_COUNT); STATES];
            probs.len_predicted = [[crate::rc::make_prob(PREDICT_PRIOR, PRIOR_COUNT); 3]; 2];
            probs.len_rest = [crate::rc::make_prob(REST_PRIOR, PRIOR_COUNT); 3];
            probs.is_target_again = [crate::rc::make_prob(AGAIN_PRIOR, PRIOR_COUNT); STATES];
            Box::new(probs)
        })
    }
}

/// [`crate::priors::PRIORS`] as the binary holds them (mostly zeros: 3.8 KB instead of
/// 25 KB): per nonzero prior (12 bits), a word with the zero priors before it in the top four
/// bits; 15 or more zeros are words of their own ([`LONG_ZEROS`] and a count) before it.
static PACKED_PRIORS: [u16; pack_priors(&mut [])] = {
    let mut out = [0; pack_priors(&mut [])];
    pack_priors(&mut out);
    out
};

/// The top bits of a [`PACKED_PRIORS`] word that counts zeros only.
const LONG_ZEROS: u16 = 15;

/// Writes [`PACKED_PRIORS`] to `out` (if long enough) and returns its length.
#[allow(clippy::cast_possible_truncation)]
const fn pack_priors(out: &mut [u16]) -> usize {
    let priors = &crate::priors::PRIORS;
    let (mut i, mut n, mut zeros) = (0, 0, 0);
    while i < priors.len() {
        if priors[i] == 0 {
            zeros += 1;
        } else {
            assert!(priors[i] < 1 << 12);
            while zeros >= LONG_ZEROS {
                let long = if zeros < 1 << 12 { zeros } else { (1 << 12) - 1 };
                if n < out.len() {
                    out[n] = LONG_ZEROS << 12 | long;
                }
                (n, zeros) = (n + 1, zeros - long);
            }
            if n < out.len() {
                out[n] = zeros << 12 | priors[i];
            }
            (n, zeros) = (n + 1, 0);
        }
        i += 1;
    }
    n
}

/// Reads [`PACKED_PRIORS`] into the probabilities: per nonzero prior, the zero priors before
/// it (passed over a stretch at a time) and its value.
struct Priors {
    words: core::slice::Iter<'static, u16>,
    /// Zero priors before the next (all the rest after the last).
    skip: usize,
    prior: u16,
}

impl Priors {
    fn new() -> Self {
        let mut priors = Self { words: PACKED_PRIORS.iter(), skip: 0, prior: 0 };
        priors.advance();
        priors
    }

    #[inline(always)]
    fn advance(&mut self) {
        let mut zeros = 0;
        self.skip = usize::MAX;
        for &word in self.words.by_ref() {
            if word >> 12 != LONG_ZEROS {
                (self.skip, self.prior) = (zeros + usize::from(word >> 12), word & 0xFFF);
                return;
            }
            zeros += usize::from(word & 0xFFF);
        }
    }

    /// The priors of the next `run` of probabilities (not inlined: `OpProbs::visit` unrolls its
    /// loop over the tables).
    #[inline(never)]
    fn fill(&mut self, mut run: &mut [Prob]) {
        loop {
            let len = run.len();
            let Some((p, rest)) = core::mem::take(&mut run).get_mut(self.skip..).and_then(<[Prob]>::split_first_mut)
            else {
                self.skip -= len;
                return;
            };
            *p = crate::rc::make_prob(self.prior, PRIOR_COUNT);
            self.advance();
            run = rest;
        }
    }
}

/// What one search for a predicted length found: the key's place in the base, the window
/// searched and the first place the key occurs in it whole. A later search for the same key
/// from no earlier on needs only the part of its window not yet covered (a word searched for
/// after every copy rescanned the same 64 KB; text long jumps at levels 3 and 5 decode 2–10%
/// faster, with the same deltas).
#[derive(Clone, Copy, Debug)]
struct Search {
    key_at: (usize, usize),
    from: usize,
    to: usize,
    found: Option<usize>,
}

impl Search {
    /// Where `base[key_at.0..key_at.1]` first occurs whole in `base[from..to]`, as
    /// `memmem::find` would find it, using and updating `last`.
    fn find(
        last: &mut Option<Self>,
        base: &[u8],
        key_at: (usize, usize),
        from: usize,
        to: usize,
    ) -> Option<usize> {
        let key = &base[key_at.0..key_at.1];
        let mut start = from;
        if let Some(m) = last.filter(|m| m.key_at == key_at && m.from <= from && !key.is_empty()) {
            match m.found {
                // The first occurrence from `m.from` on, so from `from` on too.
                Some(p) if p >= from => return (p + key.len() <= to).then_some(p),
                Some(_) => {}
                // None starts before `m.to - key.len() + 1`.
                None => start = from.max((m.to + 1).saturating_sub(key.len())),
            }
        }
        let found = if start < to {
            ndelta_memmem::find(&base[start..to], key).map(|j| start + j)
        } else {
            None
        };
        *last = Some(Self { key_at, from, to, found });
        found
    }
}

#[derive(Debug)]
pub(crate) struct Model {
    p: OpProbs,
    lit: LitCoder,
    /// Epoch of the prices a [`PricedModel`] caches.
    epoch: u32,
    copies: u32,
    /// The last search for each kind of prediction ([`Model::predicted_len`]).
    searches: [Option<Search>; 2],
    /// Whether base copies have predicted lengths: not where they are approximate (machine
    /// code, whose many copies repeat few edits).
    predicting: bool,
    /// Length of the stream coded, where copies to its end say so ([`REST_MIN`]); 0: they do not.
    rest_len: usize,
    /// Decoding: the length the last base copy's flag said it does not have (the rest, where
    /// `len_rest` read 0), else 0 ([`Model::decode_predicted`]).
    not_rest: usize,
    /// Target copies may be dictionary words ([`InlineModels::words`]).
    pub(crate) words: bool,
    word_p: WordProbs,
    /// Weights of target and base distances' lowest raw bits ([`InlineModels::soft`]).
    soft: Option<Box<[Soft; 2]>>,
}

impl Model {
    /// A model starting from the trained priors. Literal statistics are learned from the base
    /// separately, by [`Model::seed_literals`].
    pub(crate) fn new() -> Self {
        Self::with_lit(LitCoder::new())
    }

    /// Makes this model as [`Model::new`] makes it, keeping the memory of its literal tables.
    fn renew(&mut self) {
        let lit = core::mem::replace(&mut self.lit, LitCoder::unallocated());
        *self = Self::with_lit(lit.renewed());
    }

    /// A model as [`Model::new`] makes it, in the memory of the literal tables `lit` if given
    /// (an encoder's kept ones, [`crate::encode::model`]).
    pub(crate) fn reusing(lit: Option<LitCoder>) -> Self {
        Self::with_lit(lit.map_or_else(LitCoder::new, LitCoder::renewed))
    }

    /// The literal coder, whose tables an encoder keeps ([`crate::encode::give`]), an
    /// unallocated one left in its place.
    pub(crate) fn take_lit(&mut self) -> LitCoder {
        core::mem::replace(&mut self.lit, LitCoder::unallocated())
    }

    fn with_lit(lit: LitCoder) -> Self {
        Self {
            p: *OpProbs::trained(),
            lit,
            epoch: 0,
            copies: 0,
            searches: [None; 2],
            predicting: true,
            rest_len: 0,
            not_rest: 0,
            words: false,
            word_p: WordProbs { is_word: [0; STATES], rank: NumCoder::new(), form: BitTree::new() },
            soft: None,
        }
    }

    /// The price of dictionary word `rank` in form `form`.
    pub(crate) fn word_price(&self, st: &State, ctx: u16, rank: u32, form: u8) -> u32 {
        let s = st.ctx();
        price(*self.p.copy_flag_ref(st, ctx), true)
            + price(self.p.is_rep0[s], false)
            + price(self.p.is_rep[s], false)
            + price(self.p.is_target[s], true)
            + price(self.word_p.is_word[s], true)
            + self.word_p.rank.price(u64::from(rank))
            + self.word_p.form.price(usize::from(form))
    }

    /// Codes dictionary word `rank` in form `form`, `len` bytes.
    fn encode_word(&mut self, enc: &mut Encoder, st: &mut State, ctx: u16, (rank, form, len): (u32, u8, usize)) {
        debug_assert!(self.words);
        let s = st.ctx();
        enc.bit(self.p.copy_flag(st, ctx), true);
        enc.bit(&mut self.p.is_rep0[s], false);
        enc.bit(&mut self.p.is_rep[s], false);
        enc.bit(&mut self.p.is_target[s], true);
        enc.bit(&mut self.word_p.is_word[s], true);
        self.word_p.rank.encode(enc, u64::from(rank));
        self.word_p.form.encode(enc, usize::from(form));
        st.apply_word(len);
        self.after_copy();
    }

    /// Uses the models `models` names.
    /// Sets the models up for `len` bytes of new data after `base`.
    pub(crate) fn set_up(&mut self, models: InlineModels, base: &[u8], len: usize) {
        self.rest_len = len;
        self.p.binary = models.binary;
        self.p.arm64 = models.binary && crate::approx::is_arm64(base);
        self.p.near = !models.exact_targets;
        self.words = models.words;
        self.soft = models.soft.then(|| Box::new([Soft::new(), Soft::new()]));
        if models.mixed {
            self.lit.mix_binary(models.order2, models.cm, len);
        }
    }

    /// Decoder setup keeps the encoder's model choices and uses packed CM storage.
    fn set_up_decoding(&mut self, models: InlineModels, base: &[u8], len: usize) {
        if models.cm && models.mixed {
            self.set_up(InlineModels { mixed: false, ..models }, base, len);
            self.lit.mix_binary_decoding(models.order2, len);
        } else {
            self.set_up(models, base, len);
        }
    }

    /// Whether base copies have predicted lengths (see `Model::predicting`).
    pub(crate) fn predict_lengths(&mut self, on: bool) {
        self.predicting = on;
    }

    /// Codes target distances only as they are ([`InlineModels::exact_targets`]).
    pub(crate) fn exact_targets(&mut self, exact: bool) {
        self.p.near = !exact;
    }

    /// Learns literal statistics from `base`. Must happen before the first literal is coded;
    /// the decoder does it lazily, so deltas without literals skip it. Coders with order-2
    /// contexts learn both orders from a sample of `O2_SAMPLE_CHUNKS` chunks.
    pub(crate) fn seed_literals(&mut self, base: &[u8]) {
        if self.lit.is_seeded() {
            return;
        }
        if self.lit.mixes_order2() {
            self.lit.seed_from(base_sample(base, false, crate::model::O2_SAMPLE_CHUNKS), false, true);
        } else {
            self.lit.seed_from(base_sample(base, self.p.arm64, SAMPLE_CHUNKS), self.p.arm64, false);
        }
    }

    /// [`Model::seed_literals`] while encoding: level 6 may reuse the sample's index.
    pub(crate) fn seed_encoder_literals(&mut self, base: &[u8]) {
        if !crate::model::caching_samples() {
            return self.seed_literals(base);
        }
        if self.lit.is_seeded() {
            return;
        }
        if self.lit.mixes_order2() {
            self.lit.seed_encoder_from(base_sample(base, false, crate::model::O2_SAMPLE_CHUNKS), false, true);
        } else {
            self.lit.seed_from(base_sample(base, self.p.arm64, SAMPLE_CHUNKS), self.p.arm64, false);
        }
    }

    /// Every operation probability in a fixed order, for training priors.
    #[cfg(ndelta_research)]
    pub(crate) fn visit(&mut self, f: &mut dyn FnMut(&mut Prob)) {
        self.p.visit(&mut |run| run.iter_mut().for_each(&mut *f));
    }

    /// Codes the literal `byte` after the bytes `ctx` ([`lit_pair`]) in x86 field slot `slot`
    /// ([`Model::literal_slot`]), `older` the eight bytes before those ([`older_bytes`]).
    pub(crate) fn encode_literal(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        (ctx, slot, older): (u16, u8, u64),
        byte: u8,
        matched: Option<u8>,
    ) {
        crate::rc::cost_cat(0);
        enc.bit(self.p.copy_flag(st, ctx), false);
        crate::rc::cost_cat(4);
        let key = literal_key(ctx, slot);
        if self.lit.mixes() {
            self.lit.encode_mixed(
                enc,
                key,
                (before_byte(ctx), earlier_byte(ctx), older),
                byte,
                matched,
            );
        } else {
            self.lit.encode(enc, key, byte, matched);
        }
        st.push_literal();
    }

    /// A literal without the flag that says it is one.
    #[cfg(ndelta_research)]
    pub(crate) fn encode_split_literal(&mut self, enc: &mut Encoder, (ctx, slot, older): (u16, u8, u64), byte: u8, matched: Option<u8>) {
        let key = literal_key(ctx, slot);
        if self.lit.mixes() {
            self.lit.encode_mixed(enc, key, (before_byte(ctx), earlier_byte(ctx), older), byte, matched);
        } else {
            self.lit.encode(enc, key, byte, matched);
        }
    }

    /// The x86 field slot of position `i` of `data` for literal contexts: only binary
    /// contexts use one.
    #[inline]
    pub(crate) fn literal_slot(&self, data: &[u8], i: usize) -> u8 {
        if self.p.arm64 {
            arm64_slot(i)
        } else if self.p.binary {
            x86_slot(data, i)
        } else {
            0
        }
    }

    /// Allocates the literal table for context `ctx` and `slot` ahead of pricing it.
    pub(crate) fn prepare_literal(&mut self, (ctx, slot, _): (u16, u8, u64)) {
        self.lit.prepare(literal_key(ctx, slot));
    }

    #[cfg(ndelta_research)]
    pub(crate) fn literal_flag_price(&self, st: &State) -> u32 {
        price(self.p.is_copy[st.ctx()], false)
    }

    pub(crate) fn literal_price(
        &mut self,
        st: &State,
        (ctx, slot, older): (u16, u8, u64),
        byte: u8,
        matched: Option<u8>,
    ) -> u32 {
        let key = literal_key(ctx, slot);
        let literal = if self.lit.mixes() {
            self.lit
                .price_mixed(key, (before_byte(ctx), earlier_byte(ctx), older), byte, matched)
        } else {
            self.lit.price(key, byte, matched)
        };
        price(*self.p.copy_flag_ref(st, ctx), false) + literal
    }

    pub(crate) fn encode_copy(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        (copy, len): (Src, usize),
        ctx: u16,
        (base, out): (&[u8], &[u8]),
    ) {
        if let Some(word) = word_ref(copy) {
            self.encode_word(enc, st, ctx, (word.0, word.1, len));
            return;
        }
        crate::rc::cost_cat(0);
        enc.bit(self.p.copy_flag(st, ctx), true);
        self.encode_copy_body(enc, st, (copy, len), (base, out));
    }

    /// The searches that predict the length of a base copy from `offset` with at least `min`
    /// bytes: for the text `st` remembers as removed, without and with `PREDICT_CONTEXT` bytes
    /// before it (an edit made again further on, as a rename or a replacement all over a file
    /// is). A predicted length runs to the key's next occurrence in its window.
    fn predictions(&self, base: &[u8], st: &State, offset: usize, min: usize) -> [Option<Prediction>; 2] {
        // Binary data repeats few edits: its copies' flags cost more than they saved (an
        // executable's delta 473 bytes larger, decoded 6% slower), and the searches took a fifth
        // of a font's decode. Text is what has near target distances (`InlineModels::
        // exact_targets` off); binary contexts alone missed binaries that changed little.
        let Some((start, len)) = st
            .removed_for(offset)
            .filter(|_| self.predicting && !self.p.binary && self.p.near)
        else {
            return [None; 2];
        };
        let key = |context: usize| {
            let key_at = (start.checked_sub(context)?, start + len);
            base.get(key_at.0..key_at.1)?;
            let from = offset.checked_add(min.saturating_sub(context))?;
            let to = base.len().min(from.saturating_add(PREDICT_WINDOW));
            (from < to).then_some(Prediction { key_at, from, to, offset, context })
        };
        // A single removed byte occurs again anywhere; with the bytes before it, it is an edit.
        [key(0).filter(|_| len > 1), key(PREDICT_CONTEXT)]
    }

    /// The length `prediction` gives, if its key occurs in its window.
    fn predicted_len(&mut self, base: &[u8], prediction: Prediction) -> Option<usize> {
        let Prediction { key_at, from, to, offset, context } = prediction;
        let slot = usize::from(context > 0);
        Search::find(&mut self.searches[slot], base, key_at, from, to).map(|p| p + context - offset)
    }

    /// Whether `len` is the length `prediction` gives, for the encoder: only if the key ends the
    /// copy is the window searched, and only up to there (each search covers at most the bytes
    /// the copy holds).
    fn is_predicted(base: &[u8], prediction: Prediction, len: usize) -> bool {
        let Prediction { key_at, from, to, offset, context } = prediction;
        let key = &base[key_at.0..key_at.1];
        let Some(at) = (offset + len).checked_sub(context).filter(|&at| at >= from) else {
            return false;
        };
        let end = at + key.len();
        end <= to && base.get(at..end) == Some(key) && ndelta_memmem::find(&base[from..end], key) == Some(at - from)
    }

    /// Codes whether `len` is one of the predicted lengths of a copy from `offset` (class
    /// `class` of `OpProbs::len_predicted`); true if it is, and nothing else is to be coded.
    /// Each prediction's flag is coded whether or not its key occurs: the decoder searches only
    /// for a length the flag says is the prediction, so its searches cover at most the bytes
    /// it copies.
    fn encode_predicted(
        &mut self,
        enc: &mut Encoder,
        (st, base): (&State, &[u8]),
        (offset, len): (usize, usize),
        (class, min): (usize, usize),
    ) -> bool {
        let rest = self.rest_len.saturating_sub(st.pos);
        if rest >= REST_MIN {
            enc.bit(&mut self.p.len_rest[class], len == rest);
            if len == rest {
                return true;
            }
        }
        for (i, prediction) in self.predictions(base, st, offset, min).into_iter().enumerate() {
            if let Some(prediction) = prediction {
                let hit = Self::is_predicted(base, prediction, len);
                enc.bit(&mut self.p.len_predicted[i][class], hit);
                if hit {
                    return true;
                }
            }
        }
        false
    }

    /// Decodes a predicted length (see [`Model::encode_predicted`]), if the copy has one.
    fn decode_predicted(
        &mut self,
        dec: &mut Decoder<'_>,
        (st, base): (&State, &[u8]),
        offset: usize,
        (class, min): (usize, usize),
    ) -> Result<Option<usize>, Error> {
        let rest = self.rest_len.saturating_sub(st.pos);
        // Lengths are at least 1: 0 forbids none.
        self.not_rest = 0;
        if rest >= REST_MIN {
            if dec.bit(&mut self.p.len_rest[class]) {
                return Ok(Some(rest));
            }
            // A copy to the end says so (`Model::encode_predicted`): its length is not the rest.
            self.not_rest = rest;
        }
        for (i, prediction) in self.predictions(base, st, offset, min).into_iter().enumerate() {
            if let Some(prediction) = prediction
                && dec.bit(&mut self.p.len_predicted[i][class])
            {
                return self.predicted_len(base, prediction).map(Some).ok_or(Error::Corrupt);
            }
        }
        Ok(None)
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

    /// Codes a copy without the decision that it is one, after the output `out`.
    pub(crate) fn encode_copy_body(
        &mut self,
        enc: &mut Encoder,
        st: &mut State,
        (copy, len): (Src, usize),
        (base, out): (&[u8], &[u8]),
    ) {
        let s = st.ctx();
        let last = st.last();
        crate::rc::cost_cat(1);
        match copy {
            Src::Rep(0) => {
                enc.bit(&mut self.p.is_rep0[s], true);
                crate::rc::cost_cat(3);
                if !self.encode_predicted(enc, (st, base), (st.reps[0], len), (0, 1)) {
                    self.p.len[0].encode(enc, len as u64 - 1);
                }
            }
            Src::Rep(i) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], true);
                crate::rc::cost_cat(2);
                self.p.rep_index[last].encode(enc, i - 1);
                crate::rc::cost_cat(3);
                let offset = st.base_offset(copy).unwrap_or(0);
                if !self.encode_predicted(enc, (st, base), (offset, len), (1, 1)) {
                    self.p.len[1].encode(enc, len as u64 - 1);
                }
            }
            Src::Base(offset) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], false);
                enc.bit(&mut self.p.is_target[s], false);
                if let Some(repeat) = st.repeat_delta() {
                    enc.bit(&mut self.p.is_delta_rep[s], offset == repeat);
                    if offset == repeat {
                        crate::rc::cost_cat(3);
                        if !self.encode_predicted(enc, (st, base), (offset, len), (2, MIN_BASE_COPY)) {
                            self.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
                        }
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
                crate::rc::cost_cat(2);
                match self.soft.as_deref_mut() {
                    Some([_, soft]) => {
                        let at = Candidates { src: base, from: cursor, back, before: before(out) };
                        encode_soft(enc, (&mut self.p.base_dist, soft), dist, at);
                    }
                    None => self.p.base_dist.encode(enc, dist as u64 - 1),
                }
                crate::rc::cost_cat(3);
                if !self.encode_predicted(enc, (st, base), (offset, len), (2, MIN_BASE_COPY)) {
                    self.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
                }
            }
            Src::Target(dist) => {
                enc.bit(&mut self.p.is_rep0[s], false);
                enc.bit(&mut self.p.is_rep[s], false);
                enc.bit(&mut self.p.is_target[s], true);
                if self.words {
                    enc.bit(&mut self.word_p.is_word[s], false);
                }
                self.encode_target_dist(enc, st, s, dist, out);
                if st.repeats_target(dist) {
                    crate::rc::cost_cat(3);
                    self.p.len_target_rep.encode(enc, len as u64 - 1);
                } else {
                    crate::rc::cost_cat(3);
                    self.p.len[3].encode(enc, (len - MIN_TARGET_COPY) as u64);
                }
            }
        }
        st.apply(copy, len);
        self.after_copy();
    }

    /// Codes a target copy's distance in operation context `s` (see [`decode_target_dist`]).
    fn encode_target_dist(&mut self, enc: &mut Encoder, st: &State, s: usize, dist: usize, out: &[u8]) {
        let repeat = dist == st.target_dist;
        if TARGET_REP {
            enc.bit(&mut self.p.is_target_rep[s], repeat);
        }
        let again = st.target_again();
        if !(TARGET_REP && repeat) && let Some(again) = again {
            enc.bit(&mut self.p.is_target_again[s], dist == again);
        }
        if !(TARGET_REP && repeat) && again != Some(dist) {
            // The decoder reads an older distance's flag and index only while the first is set
            // (decode_target_dist): a distance of 2^32 or more pushed in as 0 clears it, and an
            // older index written then would not be read.
            let older = st.older_target(dist).filter(|_| st.older_targets[0] != 0);
            if st.older_targets[0] != 0 {
                enc.bit(&mut self.p.is_target_old[s], older.is_some());
            }
            crate::rc::cost_cat(2);
            if let Some(k) = older {
                self.p.target_old_index.encode(enc, k);
            } else {
                let near = st.near_target(dist).filter(|_| self.p.near);
                if self.p.near && st.target_dist != 0 {
                    enc.bit(&mut self.p.is_target_near[s], near.is_some());
                }
                match near {
                    Some((k, gap, below)) => {
                        self.p.target_near_index.encode(enc, k);
                        enc.bit(&mut self.p.target_near_below, below);
                        self.p.target_near_gap.encode(enc, gap);
                    }
                    None => match self.soft.as_deref_mut() {
                        Some([soft, _]) => {
                            let at = Candidates { src: out, from: out.len(), back: true, before: before(out) };
                            encode_soft(enc, (&mut self.p.target_dist, soft), dist, at);
                        }
                        None => self.p.target_dist.encode(enc, dist as u64 - 1),
                    },
                }
            }
        }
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
}

/// A [`Model`] that prices: the parser's, with caches of the prices it asks for again and
/// again, each valid in one of the model's epochs. Models that only code (decoders) have none:
/// they set up 25 KB less per stream.
#[derive(Debug)]
pub(crate) struct PricedModel {
    model: Model,
    len_cache: [[Cell<(u32, u32)>; LEN_CACHE]; 5],
    /// The same prices as plain rows, each valid for a prefix of values in one epoch.
    len_rows: [[u32; LEN_CACHE]; 5],
    len_rows_valid: [(u32, usize); 5],
    base_dist_prices: NumPrices,
    target_dist_prices: NumPrices,
}

impl core::ops::Deref for PricedModel {
    type Target = Model;

    fn deref(&self) -> &Model {
        &self.model
    }
}

impl core::ops::DerefMut for PricedModel {
    fn deref_mut(&mut self) -> &mut Model {
        &mut self.model
    }
}

impl PricedModel {
    pub(crate) fn new() -> Self {
        Self {
            model: crate::encode::model(),
            len_cache: [const { [crate::model::STALE; LEN_CACHE] }; 5],
            len_rows: [[0; LEN_CACHE]; 5],
            len_rows_valid: [(u32::MAX, 0); 5],
            base_dist_prices: NumPrices::new(),
            target_dist_prices: NumPrices::new(),
        }
    }

    /// Price split into (flags, distance, length) for research statistics.
    #[cfg(ndelta_research)]
    pub(crate) fn copy_price_parts(&self, st: &State, copy: Src, len: usize, data: (&[u8], &[u8])) -> [u32; 3] {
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
        // The source may be coded more cheaply than as a plain distance (a repeated delta, a
        // near target distance): the distance part is at most what the source costs.
        let (source, length) = (self.src_price(st, copy, 0, data), length.min(self.len_price(st, copy, len)));
        let dist = dist.min(source);
        [source - dist, dist, length]
    }

    /// Price of a target distance that is neither the last one nor an older one.
    fn fresh_target_price(&self, st: &State, s: usize, dist: usize, out: &[u8]) -> u32 {
        let near = st.near_target(dist).filter(|_| self.p.near);
        let flag = if !self.p.near || st.target_dist == 0 {
            0
        } else {
            price(self.p.is_target_near[s], near.is_some())
        };
        flag + match near {
            Some((k, gap, below)) => {
                self.p.target_near_index.price(k)
                    + price(self.p.target_near_below, below)
                    + self.p.target_near_gap.price(gap)
            }
            None => self.soft_adjust(
                0,
                self.p.target_dist.cached_price(dist as u64 - 1, &self.target_dist_prices, self.epoch),
                dist,
                Candidates { src: out, from: out.len(), back: true, before: before(out) },
            ),
        }
    }

    /// `price`, which holds distance `dist`'s lowest raw bits as direct ones, with them priced
    /// as soft weights `kind` code them at `at` once they have weighed enough distances to
    /// be used ([`crate::encode::FEW_SOFT`]): before that, pricing by them made deltas of
    /// 100-1,000 bytes larger as often as smaller.
    #[inline]
    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
    fn soft_adjust(&self, kind: usize, price: u32, dist: usize, at: Candidates<'_>) -> u32 {
        let Some(soft) = self.soft.as_deref() else { return price };
        if ((soft[0].coded + soft[1].coded) as usize) < crate::encode::FEW_SOFT {
            return price;
        }
        let low = dist.ilog2().saturating_sub(crate::model::MODELED_BITS).min(crate::soft::LOW_BITS);
        if low == 0 {
            return price;
        }
        let lo = dist >> low << low;
        let soft = soft[kind].price(at, (lo, 1 << low), dist - lo);
        (price as i32 - ((low as i32) << crate::rc::PRICE_FRAC) + soft).max(0) as u32
    }

    /// Price of announcing a copy and its source, without the length.
    #[cfg(ndelta_research)]
    pub(crate) fn src_price(&self, st: &State, copy: Src, ctx: u16, data: (&[u8], &[u8])) -> u32 {
        self.src_price_after(&self.kind_prices(st, ctx), st, copy, data)
    }

    /// The prices of the copy flag and the flags that tell a copy's kind, the same for every
    /// copy from state `st` after context `ctx`.
    pub(crate) fn kind_prices(&self, st: &State, ctx: u16) -> KindPrices {
        let s = st.ctx();
        let flag = price(*self.p.copy_flag_ref(st, ctx), true);
        let not_rep = flag + price(self.p.is_rep0[s], false) + price(self.p.is_rep[s], false);
        KindPrices {
            rep0: flag + price(self.p.is_rep0[s], true),
            rep: flag + price(self.p.is_rep0[s], false) + price(self.p.is_rep[s], true),
            base: not_rep + price(self.p.is_target[s], false),
            target: not_rep + price(self.p.is_target[s], true),
        }
    }

    /// [`Model::src_price`], with the state's [`Model::kind_prices`] given.
    pub(crate) fn src_price_after(&self, kinds: &KindPrices, st: &State, copy: Src, (base, out): (&[u8], &[u8])) -> u32 {
        let s = st.ctx();
        let last = st.last();
        let mut total;
        match copy {
            Src::Rep(0) => {
                total = kinds.rep0;
            }
            Src::Rep(i) => {
                total = kinds.rep + self.p.rep_index[last].price(i - 1);
            }
            Src::Base(offset) => {
                let cursor = st.reps[0];
                let back = offset < cursor;
                let dist = if back {
                    cursor - offset
                } else {
                    offset - cursor
                };
                total = kinds.base;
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
                total = self.soft_adjust(1, total, dist, Candidates { src: base, from: cursor, back, before: before(out) });
            }
            Src::Target(dist) => {
                total = kinds.target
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
                                        + self.fresh_target_price(st, s, dist, out)
                                }
                                None => self.fresh_target_price(st, s, dist, out),
                            }
                    };
            }
        }
        total
    }
    /// Price of a copy length.
    #[cfg(ndelta_research)]
    pub(crate) fn len_price(&self, st: &State, copy: Src, len: usize) -> u32 {
        let (coder, min) = Model::len_coder(st, copy);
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
            self.make_len_prices(coder, from, count);
            self.len_rows_valid[coder] = (self.epoch, count);
        }
        &self.len_rows[coder][..count]
    }

    #[inline(never)]
    fn make_len_prices(&mut self, coder: usize, from: usize, count: usize) {
        if count - from >= 8 {
            let mut parts = None;
            let model = self.model.len_coder_ref(coder);
            for value in from..count {
                let cell = &self.len_cache[coder][value];
                let (cached, epoch) = cell.get();
                let fresh = if epoch == self.epoch {
                    cached
                } else {
                    let parts = parts.get_or_insert_with(NumPrices::<{ LEN_CACHE.ilog2() as usize + 1 }>::new);
                    let price = model.cached_price(value as u64, parts, 0);
                    cell.set((price, self.epoch));
                    price
                };
                self.len_rows[coder][value] = fresh;
            }
        } else {
            for value in from..count {
                self.len_rows[coder][value] = self.coded_len_price(coder, value);
            }
        }
    }

    /// [`Model::len_prices`] made before, unchanged since.
    #[inline]
    pub(crate) fn len_prices_made(&self, coder: usize, count: usize) -> &[u32] {
        debug_assert!(self.len_rows_valid[coder] >= (self.epoch, count), "length row {coder} not made");
        &self.len_rows[coder][..count]
    }
}

/// The price of the copy flag plus the flags that announce each kind of copy, from one state
/// in one context ([`Model::kind_prices`]).
#[derive(Clone, Copy)]
pub(crate) struct KindPrices {
    rep0: u32,
    rep: u32,
    base: u32,
    target: u32,
}

impl KindPrices {
    /// A price no copy from `copy`'s kind goes below in [`Model::src_price_after`]: its flags,
    /// less the raw distance bits soft weights may price for nothing in a base copy.
    pub(crate) fn floor(&self, copy: Src) -> u32 {
        match copy {
            Src::Rep(0) => self.rep0,
            Src::Rep(_) => self.rep,
            Src::Base(_) => self.base.saturating_sub(crate::soft::LOW_BITS << crate::rc::PRICE_FRAC),
            Src::Target(_) => self.target,
        }
    }
}

/// Length values whose prices are cached (see `encode::LEN_ROW`).
const LEN_CACHE: usize = 128;
const EPOCH_COPIES: u32 = 1;

const SAMPLE_CHUNK: usize = 1024;
const SAMPLE_CHUNKS: usize = 4;
/// The most base bytes the order-2 models learn from ([`Model::seed_literals`]).
pub(crate) const O2_SAMPLE: usize = SAMPLE_CHUNK * crate::model::O2_SAMPLE_CHUNKS;

/// Up to `chunks` evenly spaced chunks of the base, enough to estimate byte statistics.
pub(crate) fn base_sample(base: &[u8], aligned: bool, chunks: usize) -> impl Iterator<Item = &[u8]> + Clone {
    let whole = base.len() <= SAMPLE_CHUNK * chunks;
    let step = if whole {
        base.len().max(1)
    } else if aligned {
        (base.len() / chunks) & !3
    } else {
        base.len() / chunks
    };
    let len = if whole { base.len() } else { SAMPLE_CHUNK };
    base.chunks(step).map(move |c| &c[..len.min(c.len())])
}

/// The eight bytes three to ten before position `i` of `data`, the nearest lowest (0 before
/// the start): the context-mixing model's longer contexts.
#[inline]
pub(crate) fn older_bytes(data: &[u8], i: usize) -> u64 {
    let from = i.saturating_sub(10);
    let to = i.saturating_sub(2);
    data[from..to].iter().fold(0, |acc, &b| acc << 8 | u64::from(b))
}

/// Context of the adaptive literal model: the byte before position `i` and in the high byte
/// the one before that (0 before the start).
#[inline]
pub(crate) fn lit_pair(data: &[u8], i: usize) -> u16 {
    let before = if i == 0 { 0 } else { data[i - 1] };
    let earlier = if i < 2 { 0 } else { data[i - 2] };
    u16::from(earlier) << 8 | u16::from(before)
}

/// The literal model's table key: the byte before, or inside an x86 field its slot alone
/// (the byte before is then part of the same address or displacement, and splitting by it
/// only spreads the field's few bytes over many tables). A slot's table starts from the
/// statistics after byte 0.
#[inline]
const fn literal_key(ctx: u16, slot: u8) -> u16 {
    match slot {
        0 => ctx & 0xff,
        ARM64_SLOT.. => ((slot - ARM64_SLOT + 1) as u16) << 8 | ctx & 0xff,
        _ => (slot as u16) << 8,
    }
}

/// Slots from here are ARM64 ones ([`arm64_slot`]): the place in an instruction, which with the
/// byte before keys the literal's context.
const ARM64_SLOT: u8 = 0x80;

/// The ARM64 slot of position `i`: instructions are four bytes, at multiples of four.
#[allow(clippy::cast_possible_truncation)]
const fn arm64_slot(i: usize) -> u8 {
    ARM64_SLOT + (i & 3) as u8
}

/// Properties of x86-64 bytes for [`x86_slot`].
const X86_REL32_OP: u8 = 1;
const X86_JCC: u8 = 2;
const X86_RIP_MODRM: u8 = 4;
const X86_RIP_OP: u8 = 8;

pub(crate) const X86: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0;
    while b < 256 {
        let mut f = 0;
        if b == 0xe8 || b == 0xe9 {
            f |= X86_REL32_OP;
        }
        if b >= 0x80 && b <= 0x8f {
            f |= X86_JCC;
        }
        if b & 0xc7 == 0x05 {
            f |= X86_RIP_MODRM;
        }
        f |= match b {
            0x01 | 0x03 | 0x0b | 0x10..=0x13 | 0x23 | 0x28 | 0x29 | 0x2a | 0x2b | 0x2e | 0x2f
            | 0x33 | 0x38 | 0x39 | 0x3a | 0x3b | 0x54 | 0x57 | 0x58 | 0x59 | 0x5c | 0x5e
            | 0x63 | 0x6f | 0x7f | 0x80 | 0x81 | 0x83 | 0x85 | 0x87 | 0x88 | 0x89 | 0x8a
            | 0x8b | 0x8d | 0xb6 | 0xb7 | 0xc6 | 0xc7 | 0xff => X86_RIP_OP,
            _ => 0,
        };
        table[b] = f;
        b += 1;
    }
    table
};

#[cfg(test)]
fn x86_slot_by_search(data: &[u8], i: usize) -> u8 {
    let at = |k: usize| X86[usize::from(data[i - k])];
    for k in 1..=4.min(i) {
        let f = at(k);
        if f & X86_REL32_OP != 0 || (f & X86_JCC != 0 && k < i && data[i - k - 1] == 0x0f) {
            return u8::try_from(k).unwrap_or(0);
        }
    }
    for k in 1..=4.min(i.saturating_sub(1)) {
        if at(k) & X86_RIP_MODRM != 0 && at(k + 1) & X86_RIP_OP != 0 {
            return u8::try_from(4 + k).unwrap_or(0);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn length_rows_preserve_cached_prices() {
        let mut row = super::PricedModel::new();
        let scalar = super::PricedModel::new();
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        for epoch in 1..=3 {
            row.model.p.visit(&mut |probs| {
                for prob in probs {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    *prob = rng as u16;
                }
            });
            row.model.epoch = epoch;
            for coder in 0..5 {
                for from in 0..=super::LEN_CACHE {
                    for count in from..=super::LEN_CACHE {
                        row.len_rows_valid[coder] = (epoch, from);
                        for value in 0..super::LEN_CACHE {
                            let price = row.len_coder_ref(coder).price(value as u64) + value as u32;
                            let entry = (price, if value % 3 == 0 { epoch } else { epoch - 1 });
                            row.len_cache[coder][value].set(entry);
                            scalar.len_cache[coder][value].set(entry);
                            row.len_rows[coder][value] = price;
                        }
                        let mut expected = row.len_rows[coder][..from].to_vec();
                        for value in from..count {
                            let (price, e) = scalar.len_cache[coder][value].get();
                            expected.push(if e == epoch { price } else { row.len_coder_ref(coder).price(value as u64) });
                        }
                        assert_eq!(row.len_prices(coder, count), expected, "{epoch} {coder} {from} {count}");
                        for value in count..super::LEN_CACHE {
                            assert_eq!(row.len_cache[coder][value].get(), scalar.len_cache[coder][value].get());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn packed_priors_expand_exactly() {
        let mut expanded = Vec::new();
        let mut packed = super::Priors::new();
        while packed.skip != usize::MAX {
            expanded.extend(core::iter::repeat_n(0, packed.skip));
            expanded.push(packed.prior);
            packed.advance();
        }
        let priors = &crate::priors::PRIORS;
        assert!(priors[expanded.len()..].iter().all(|&p| p == 0));
        assert_eq!(expanded, priors[..expanded.len()]);
    }

    #[test]
    fn x86_slots_match_a_plain_search() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut data = Vec::new();
        for _ in 0..200_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Mostly bytes that matter to the search.
            let pick = [0xe8, 0xe9, 0x0f, 0x85, 0x8d, 0x05, 0x15, 0x48, 0x00, 0xff];
            #[allow(clippy::cast_possible_truncation)]
            data.push(if state.is_multiple_of(4) { state as u8 } else { pick[(state >> 8) as usize % 10] });
        }
        let mut state = super::X86State::default();
        for i in 0..data.len() {
            assert_eq!(super::x86_slot(&data, i), super::x86_slot_by_search(&data, i), "{i}");
            assert_eq!(state.slot(), super::x86_slot(&data, i), "{i}");
            if i % 7 == 0 {
                assert_eq!(super::X86State::of(&data[..i]), state, "{i}");
            }
            state = state.step(data[i]);
        }
    }
}

/// Where position `i` of `data` falls in an x86-64 32-bit field, if it seems to: 1 to 4 for
/// the bytes after a call or jump opcode (`E8`, `E9`, `0F 80`..`0F 8F`), 5 to 8 after a
/// RIP-relative `ModRM` byte (`05`, `0D`, ..`3D`) behind a common opcode; else 0. The nearest
/// call or jump wins, then the nearest RIP-relative operand.
#[inline]
pub(crate) fn x86_slot(data: &[u8], i: usize) -> u8 {
    // The five bytes before `i`, nearest first in the low bits (zeros before the start; no
    // flags are set for zero).
    let window = if i >= 8 {
        u64::from_be_bytes(data[i - 8..i].try_into().unwrap_or([0; 8]))
    } else {
        data[..i].iter().fold(0u64, |w, &b| w << 8 | u64::from(b))
    };
    #[allow(clippy::cast_possible_truncation)]
    let byte = |k: u32| (window >> (8 * k)) as u8;
    let flags = |k: u32| u32::from(X86[usize::from(byte(k))]);
    let (f1, f2, f3, f4, f5) = (flags(0), flags(1), flags(2), flags(3), flags(4));
    let jcc = |f: u32, k: u32| f & u32::from(byte(k) == 0x0f) << 1;
    // Bit k-1: position i-k starts a call/jump field; then the same for RIP-relative operands.
    let rel = (f1 & u32::from(X86_REL32_OP) | jcc(f1, 1) >> 1)
        | (f2 & u32::from(X86_REL32_OP) | jcc(f2, 2) >> 1) << 1
        | (f3 & u32::from(X86_REL32_OP) | jcc(f3, 3) >> 1) << 2
        | (f4 & u32::from(X86_REL32_OP) | jcc(f4, 4) >> 1) << 3;
    let rip = |modrm: u32, op: u32| (modrm >> 2) & (op >> 3) & 1;
    let rip = rip(f1, f2) | rip(f2, f3) << 1 | rip(f3, f4) << 2 | rip(f4, f5) << 3;
    #[allow(clippy::cast_possible_truncation)]
    if rel != 0 {
        rel.trailing_zeros() as u8 + 1
    } else if rip != 0 {
        rip.trailing_zeros() as u8 + 5
    } else {
        0
    }
}

/// [`x86_slot`] kept up to date as bytes are appended, for the decoder: the slot depends
/// only on the last six bytes. Bits 0-2: distance to the nearest call or jump opcode within 4
/// (0: none); bits 3-5: the same for a RIP-relative `ModRM` byte; bit 6: the last byte was
/// `0F`; bit 7: the last byte can be a RIP-relative instruction's opcode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct X86State(u8);

/// The next distance to an opcode `d` (1-4) bytes back, after one more byte; 0 beyond 4.
pub(crate) const X86_FARTHER: [u8; 8] = [0, 2, 3, 4, 0, 0, 0, 0];

impl X86State {
    /// The state after byte `b`.
    #[inline(always)]
    pub(crate) fn step(self, b: u8) -> Self {
        let f = X86[usize::from(b)];
        let s = self.0;
        let rel_hit = f & X86_REL32_OP != 0 || (f & X86_JCC != 0 && s & 0x40 != 0);
        let rip_hit = f & X86_RIP_MODRM != 0 && s & 0x80 != 0;
        let rel = if rel_hit { 1 } else { X86_FARTHER[usize::from(s & 7)] };
        let rip = if rip_hit {
            1
        } else {
            X86_FARTHER[usize::from(s >> 3 & 7)]
        };
        let prev = u8::from(b == 0x0f) << 6 | u8::from(f & X86_RIP_OP != 0) << 7;
        Self(rel | rip << 3 | prev)
    }

    /// The state at the end of `data`.
    pub(crate) fn of(data: &[u8]) -> Self {
        data[data.len().saturating_sub(6)..]
            .iter()
            .fold(Self::default(), |s, &b| s.step(b))
    }

    /// The [`x86_slot`] of the position after the bytes so far.
    #[inline(always)]
    pub(crate) const fn slot(self) -> u8 {
        let rel = self.0 & 7;
        let rip = self.0 >> 3 & 7;
        if rel != 0 {
            rel
        } else if rip != 0 {
            4 + rip
        } else {
            0
        }
    }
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
pub(crate) const EARLIER_CLASS: [u16; 256] = {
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

/// Operations coded in a form the encoder does not write (CANON-1, clean-room/REVIEW5 rows 13
/// and 14): built here by hand from the model's coders, as `Model::encode_copy` codes them but
/// for the form forced.
#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod canon_tests {
    use super::*;

    #[derive(Clone, Copy)]
    enum Force {
        /// A target copy by an older distance's index.
        Older(usize),
        /// A target copy by a near code: index, gap less one, below.
        Near(usize, usize, bool),
        /// A target copy by its distance.
        Fresh,
        /// A base copy by its distance from the cursor.
        BaseFresh,
        /// A repeat-0 copy whose rest flag reads 0, then its length.
        NotRest,
    }

    fn forced(model: &mut Model, enc: &mut Encoder, st: &mut State, (copy, len): (Src, usize), ctx: u16, base: &[u8], force: Force) {
        let s = st.ctx();
        let last = st.last();
        enc.bit(model.p.copy_flag(st, ctx), true);
        let p = &mut model.p;
        enc.bit(&mut p.is_rep0[s], matches!(force, Force::NotRest));
        match (copy, force) {
            (Src::Target(dist), Force::Older(_) | Force::Near(..) | Force::Fresh) => {
                enc.bit(&mut p.is_rep[s], false);
                enc.bit(&mut p.is_target[s], true);
                enc.bit(&mut p.is_target_rep[s], false);
                if st.target_again().is_some() {
                    enc.bit(&mut p.is_target_again[s], false);
                }
                if st.older_targets[0] != 0 {
                    enc.bit(&mut p.is_target_old[s], matches!(force, Force::Older(_)));
                }
                if let Force::Older(k) = force {
                    p.target_old_index.encode(enc, k);
                } else {
                    if p.near && st.target_dist != 0 {
                        enc.bit(&mut p.is_target_near[s], matches!(force, Force::Near(..)));
                    }
                    if let Force::Near(k, gap, below) = force {
                        p.target_near_index.encode(enc, k);
                        enc.bit(&mut p.target_near_below, below);
                        p.target_near_gap.encode(enc, gap);
                    } else {
                        p.target_dist.encode(enc, dist as u64 - 1);
                    }
                }
                if st.repeats_target(dist) {
                    p.len_target_rep.encode(enc, len as u64 - 1);
                } else {
                    p.len[3].encode(enc, (len - MIN_TARGET_COPY) as u64);
                }
            }
            (Src::Base(offset), Force::BaseFresh) => {
                enc.bit(&mut p.is_rep[s], false);
                enc.bit(&mut p.is_target[s], false);
                if st.repeat_delta().is_some() {
                    enc.bit(&mut p.is_delta_rep[s], false);
                }
                let cursor = st.reps[0];
                enc.bit(&mut p.sign[usize::from(last == Class::Lit as usize)], offset < cursor);
                p.base_dist.encode(enc, offset.abs_diff(cursor) as u64 - 1);
                if !model.encode_predicted(enc, (st, base), (offset, len), (2, MIN_BASE_COPY)) {
                    model.p.len[2].encode(enc, (len - MIN_BASE_COPY) as u64);
                }
            }
            (Src::Rep(0), Force::NotRest) => {
                assert!(model.rest_len.saturating_sub(st.pos) >= REST_MIN);
                enc.bit(&mut p.len_rest[0], false);
                let mut hit = false;
                for (i, prediction) in model.predictions(base, st, st.reps[0], 1).into_iter().enumerate() {
                    if let Some(prediction) = prediction {
                        hit = Model::is_predicted(base, prediction, len);
                        enc.bit(&mut model.p.len_predicted[i][0], hit);
                        if hit {
                            break;
                        }
                    }
                }
                if !hit {
                    model.p.len[0].encode(enc, len as u64 - 1);
                }
            }
            _ => panic!("no such form"),
        }
        st.apply(copy, len);
        model.after_copy();
    }

    /// `ops` coded inline as `write_inline` codes them with the plain models, operation `at`
    /// in the form `force`.
    fn inline(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], force: Option<(usize, Force)>) -> Vec<u8> {
        let mut enc = Encoder::new(Vec::new());
        let mut model = Model::new();
        model.set_up(InlineModels::PLAIN, base, new.len());
        model.seed_encoder_literals(base);
        model.predict_lengths(true);
        let mut st = State::at(0);
        let mut i = 0;
        for (k, &(src, len)) in ops.iter().enumerate() {
            match src {
                None => {
                    for p in i..i + len {
                        let matched = st.match_byte(base, &new[..p]);
                        let key = (lit_pair(new, p), model.literal_slot(new, p), older_bytes(new, p));
                        model.encode_literal(&mut enc, &mut st, key, new[p], matched);
                    }
                }
                Some(src) => match force {
                    Some((at, f)) if at == k => forced(&mut model, &mut enc, &mut st, (src, len), lit_pair(new, i), base, f),
                    _ => model.encode_copy(&mut enc, &mut st, (src, len), lit_pair(new, i), (base, &new[..i])),
                },
            }
            i += len;
        }
        assert_eq!(i, new.len());
        enc.finish(0)
    }

    fn decode(base: &[u8], stream: &[u8], new_len: usize) -> Result<Vec<u8>, Error> {
        decode_plain(Vec::new(), new_len, |out| decode_output(base, stream, new_len, 0, out, &mut Spare::default()))
    }

    /// The output of `ops` from `base`.
    fn rebuilt(base: &[u8], ops: &[(Option<Src>, usize)], literals: &[u8]) -> Vec<u8> {
        let (mut out, mut lit, mut st) = (Vec::new(), literals.iter(), State::at(0));
        for &(src, len) in ops {
            match src {
                None => out.extend(lit.by_ref().take(len)),
                Some(Src::Target(d)) => (0..len).for_each(|_| out.push(out[out.len() - d])),
                Some(src) => {
                    let o = st.base_offset(src).unwrap_or_else(|| panic!("a base copy"));
                    out.extend_from_slice(&base[o..o + len]);
                }
            }
            match src {
                None => st.push_literals(len),
                Some(src) => st.apply(src, len),
            }
        }
        out
    }

    /// Asserts that `ops` decode as coded and that operation `at` forced into each of
    /// `refused` is corrupt, into each of `same` the encoder's own bytes.
    fn check(base: &[u8], ops: &[(Option<Src>, usize)], literals: &[u8], at: usize, refused: &[Force], same: &[Force]) {
        let new = rebuilt(base, ops, literals);
        let canonical = inline(base, &new, ops, None);
        assert_eq!(decode(base, &canonical, new.len()).as_deref(), Ok(&new[..]));
        for &f in same {
            assert_eq!(inline(base, &new, ops, Some((at, f))), canonical, "the encoder's form");
        }
        for &f in refused {
            let alias = inline(base, &new, ops, Some((at, f)));
            assert_ne!(alias, canonical);
            assert_eq!(decode(base, &alias, new.len()), Err(Error::Corrupt));
        }
    }

    /// A target distance that the older distances hold only behind a cleared first slot (a
    /// distance of 2^32 or more pushed in as 0): the encoder wrote its older index without the
    /// flag, which the decoder does not read while the first slot is clear, so the decoder took
    /// the index's bits for the next fields and lost sync (the second distance came out wrong).
    /// Now such a distance is coded as any other.
    #[test]
    fn older_distances_behind_a_cleared_slot_stay_in_sync() {
        let mut st = State::at(0);
        st.target_dist = 5000;
        st.older_targets = [0, 3000, 0];
        let out = vec![0u8; 8192];
        let s = st.ctx();
        let mut model = Model::new();
        let mut enc = Encoder::new(Vec::new());
        for dist in [3000, 7000, 3000] {
            model.encode_target_dist(&mut enc, &st, s, dist, &out);
        }
        let stream = enc.finish(0);
        let (mut dec, mut p) = (Decoder::new(&stream), Model::new().p);
        for dist in [3000, 7000, 3000] {
            assert_eq!(decode_target_dist(&mut dec, (&mut p, None), &st, s, &out), Ok(dist));
        }
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect()
    }

    /// Target distances coded in a later form than the first that codes them: a fresh distance
    /// equal to the target distance, to the again distance or to an older one, an older index
    /// equal to the again distance, near codes that are not the closest or that `near_target`
    /// does not give (a recent distance below 1024, a value equal to the target distance), and
    /// a fresh distance a near code gives. Never written by the encoder: `encode_target_dist`
    /// takes repeat, again, older, near, fresh in that order. Clean-room/REVIEW5 row 13.
    #[test]
    fn target_distances_take_the_first_form() {
        let t = |d| Some(Src::Target(d));
        // Fresh = target distance (3), again 4.
        check(b"", &[(None, 3), (t(3), 3), (None, 1), (t(3), 3)], b"abcX", 3, &[Force::Fresh], &[]);
        // Fresh = again (4).
        check(b"", &[(None, 3), (t(3), 3), (None, 1), (t(4), 4)], b"abcX", 3, &[Force::Fresh], &[]);
        // Older 4 = again 4; then again 5, where older is the form and fresh 4 is refused.
        check(b"", &[(None, 4), (t(4), 4), (None, 2), (t(6), 3), (None, 1), (t(4), 4)], b"abcdXYZ", 5, &[Force::Older(0)], &[]);
        check(b"", &[(None, 4), (t(4), 4), (None, 2), (t(6), 3), (None, 2), (t(4), 4)], b"abcdXYZW", 5, &[Force::Fresh], &[Force::Older(0)]);
        // Near codes, after 1100 literals.
        let lits = noise(1103);
        let near = |first: usize, then: usize| vec![(None, 1100), (t(first), 8), (None, 1), (t(then), 8)];
        check(b"", &near(1050, 1052), &lits, 3, &[Force::Fresh], &[Force::Near(0, 1, false)]);
        check(b"", &near(1000, 1002), &lits, 3, &[Force::Near(0, 1, false)], &[Force::Fresh]);
        let mut three = near(1050, 1060);
        three.extend([(None, 1), (t(1056), 8)]);
        check(b"", &three, &lits, 5, &[Force::Near(1, 5, false), Force::Fresh], &[Force::Near(0, 3, true)]);
        // A near code (from 1050) for the target distance 1060.
        let mut again = near(1050, 1060);
        again.extend([(None, 1), (t(1060), 8)]);
        check(b"", &again, &lits, 5, &[Force::Near(1, 9, false), Force::Fresh], &[]);
    }

    /// A base copy by its distance from the cursor to the repeat delta's position. Never
    /// written by the encoder: `encode_copy_body` codes that position by `is_delta_rep`.
    /// Clean-room/REVIEW5 row 14.
    #[test]
    fn repeat_delta_positions_take_their_flag() {
        let base: Vec<u8> = (0..100).collect();
        let b = |o| Some(Src::Base(o));
        check(&base, &[(b(10), 4), (None, 1), (b(24), 4)], b"X", 2, &[Force::BaseFresh], &[]);
        // Elsewhere the distance is the form.
        check(&base, &[(b(10), 4), (None, 1), (b(30), 4)], b"X", 2, &[], &[Force::BaseFresh]);
    }

    /// A base-sourced copy to the end of the stream whose rest flag reads 0 and whose length is
    /// the rest. Never written by the encoder: `encode_predicted` codes such a length by the
    /// flag. Clean-room/REVIEW5 row 14.
    #[test]
    fn copies_to_the_end_take_the_rest_flag() {
        let base = noise(40);
        check(&base, &[(Some(Src::Rep(0)), 16)], b"", 0, &[Force::NotRest], &[]);
        // Short of the end, the length is coded.
        check(&base, &[(Some(Src::Rep(0)), 15), (None, 1)], b"!", 0, &[], &[Force::NotRest]);
    }
}
