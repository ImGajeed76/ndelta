//! What the LZMA decoder and encoder share: properties, probabilities, the state machine.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

pub(crate) const MATCH_LEN_MIN: u32 = 2;
pub(crate) const LEN_LOW_SYMBOLS: u32 = 8;
pub(crate) const LEN_MID_SYMBOLS: u32 = 8;
pub(crate) const LEN_HIGH_SYMBOLS: u32 = 256;
pub(crate) const MATCH_LEN_MAX: u32 = MATCH_LEN_MIN + LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS + LEN_HIGH_SYMBOLS - 1;
pub(crate) const POS_STATES_MAX: usize = 1 << 4;
/// Distance slots below this are the distance itself.
pub(crate) const START_POS_MODEL_INDEX: u32 = 4;
/// Distance slots below this code their low bits with probabilities (`pos_special`).
pub(crate) const END_POS_MODEL_INDEX: u32 = 14;
pub(crate) const FULL_DISTANCES: u32 = 1 << (END_POS_MODEL_INDEX >> 1);
pub(crate) const ALIGN_BITS: u32 = 4;
pub(crate) const ALIGN_SIZE: u32 = 1 << ALIGN_BITS;
pub(crate) const DIST_STATES: usize = 4;
pub(crate) const DIST_SLOTS: usize = 64;
pub(crate) const STATES: usize = 12;
/// Probabilities start in the middle (of 11 bits).
pub(crate) const PROB_INIT: u16 = 1 << 10;

/// The distance state of a match length (lengths 2, 3, 4 and longer).
#[inline(always)]
pub(crate) fn len_to_pos_state(len: u32) -> usize {
    (len - MATCH_LEN_MIN).min(DIST_STATES as u32 - 1) as usize
}

/// Literal context bits, literal position bits and position bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Props {
    pub(crate) lc: u32,
    pub(crate) lp: u32,
    pub(crate) pb: u32,
}

impl Props {
    /// From the LZMA2 properties byte (`lc + lp <= 4`).
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        if byte > (4 * 5 + 4) * 9 + 8 {
            return None;
        }
        let byte = u32::from(byte);
        let props = Self { lc: byte % 9, lp: byte / 9 % 5, pb: byte / 45 };
        (props.lc + props.lp <= 4).then_some(props)
    }

    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn byte(self) -> u8 {
        ((self.pb * 5 + self.lp) * 9 + self.lc) as u8
    }
}

/// Probabilities of a length coder.
#[derive(Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct LenProbs {
    pub(crate) choice: u16,
    pub(crate) choice2: u16,
    pub(crate) low: [[u16; LEN_LOW_SYMBOLS as usize]; POS_STATES_MAX],
    pub(crate) mid: [[u16; LEN_MID_SYMBOLS as usize]; POS_STATES_MAX],
    pub(crate) high: [u16; LEN_HIGH_SYMBOLS as usize],
}

impl LenProbs {
    const fn new() -> Self {
        Self {
            choice: PROB_INIT,
            choice2: PROB_INIT,
            low: [[PROB_INIT; LEN_LOW_SYMBOLS as usize]; POS_STATES_MAX],
            mid: [[PROB_INIT; LEN_MID_SYMBOLS as usize]; POS_STATES_MAX],
            high: [PROB_INIT; LEN_HIGH_SYMBOLS as usize],
        }
    }
}

/// All probabilities of an LZMA coder.
#[derive(Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct Probs {
    /// `0x300` per literal context (`lc + lp` bits).
    pub(crate) literal: Vec<u16>,
    pub(crate) is_match: [[u16; POS_STATES_MAX]; STATES],
    pub(crate) is_rep: [u16; STATES],
    pub(crate) is_rep0: [u16; STATES],
    pub(crate) is_rep1: [u16; STATES],
    pub(crate) is_rep2: [u16; STATES],
    pub(crate) is_rep0_long: [[u16; POS_STATES_MAX]; STATES],
    pub(crate) pos_slot: [[u16; DIST_SLOTS]; DIST_STATES],
    /// The low bits of distance slots 4–13, reverse bit trees: the tree of a slot with base
    /// distance `base` starts at `base - slot` (one more than xz's index, so that its first
    /// node, at 1, is never below 0).
    pub(crate) pos_special: [u16; (FULL_DISTANCES - END_POS_MODEL_INDEX) as usize + 1],
    pub(crate) pos_align: [u16; ALIGN_SIZE as usize],
    pub(crate) match_len: LenProbs,
    pub(crate) rep_len: LenProbs,
}

impl Probs {
    #[allow(clippy::disallowed_methods)] // literal probabilities: 0x300 << (lc + lp), lc + lp at most 4
    pub(crate) fn new(props: Props) -> Box<Self> {
        Box::new(Self {
            literal: vec![PROB_INIT; 0x300 << (props.lc + props.lp)],
            is_match: [[PROB_INIT; POS_STATES_MAX]; STATES],
            is_rep: [PROB_INIT; STATES],
            is_rep0: [PROB_INIT; STATES],
            is_rep1: [PROB_INIT; STATES],
            is_rep2: [PROB_INIT; STATES],
            is_rep0_long: [[PROB_INIT; POS_STATES_MAX]; STATES],
            pos_slot: [[PROB_INIT; DIST_SLOTS]; DIST_STATES],
            pos_special: [PROB_INIT; (FULL_DISTANCES - END_POS_MODEL_INDEX) as usize + 1],
            pos_align: [PROB_INIT; ALIGN_SIZE as usize],
            match_len: LenProbs::new(),
            rep_len: LenProbs::new(),
        })
    }
}

/// The LZMA state: what the last symbols were (0–6 after a literal).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct State(u8);

impl State {
    #[inline(always)]
    pub(crate) fn index(self) -> usize {
        usize::from(self.0)
    }

    #[inline(always)]
    pub(crate) fn is_literal(self) -> bool {
        self.0 < 7
    }

    #[inline(always)]
    pub(crate) fn update_literal(&mut self) {
        self.0 = match self.0 {
            0..=3 => 0,
            4..=9 => self.0 - 3,
            _ => self.0 - 6,
        };
    }

    #[inline(always)]
    pub(crate) fn update_match(&mut self) {
        self.0 = if self.0 < 7 { 7 } else { 10 };
    }

    #[inline(always)]
    pub(crate) fn update_long_rep(&mut self) {
        self.0 = if self.0 < 7 { 8 } else { 11 };
    }

    #[inline(always)]
    pub(crate) fn update_short_rep(&mut self) {
        self.0 = if self.0 < 7 { 9 } else { 11 };
    }
}
