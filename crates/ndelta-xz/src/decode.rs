//! LZMA2 decoding (into one output buffer that is also the dictionary).

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::lzma::{
    ALIGN_BITS, END_POS_MODEL_INDEX, LEN_LOW_SYMBOLS, LEN_MID_SYMBOLS, MATCH_LEN_MIN,
    Probs, Props, START_POS_MODEL_INDEX, State, len_to_pos_state,
};

/// A range decoder over one LZMA2 chunk's compressed bytes.
struct RangeDecoder<'a> {
    data: &'a [u8],
    at: usize,
    range: u32,
    code: u32,
}

const TOP: u32 = 1 << 24;
const BIT_MODEL_TOTAL_BITS: u32 = 11;
const MOVE_BITS: u32 = 5;

impl<'a> RangeDecoder<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        // The first byte is always 0.
        if data.len() < 5 || data[0] != 0 {
            return None;
        }
        let code = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
        Some(Self { data, at: 5, range: u32::MAX, code })
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < TOP {
            self.range <<= 8;
            // Past the end reads zeros: the chunk is then corrupt, which the caller notices
            // from `finished`.
            let byte = self.data.get(self.at).copied().unwrap_or(0);
            self.at += 1;
            self.code = (self.code << 8) | u32::from(byte);
        }
    }

    #[inline(always)]
    fn bit(&mut self, prob: &mut u16) -> u32 {
        self.normalize();
        let bound = (self.range >> BIT_MODEL_TOTAL_BITS) * u32::from(*prob);
        if self.code < bound {
            self.range = bound;
            *prob += ((1 << BIT_MODEL_TOTAL_BITS) - *prob) >> MOVE_BITS;
            0
        } else {
            self.range -= bound;
            self.code -= bound;
            *prob -= *prob >> MOVE_BITS;
            1
        }
    }

    #[inline(always)]
    fn tree(&mut self, probs: &mut [u16], bits: u32) -> u32 {
        let mut m = 1;
        for _ in 0..bits {
            m = (m << 1) | self.bit(&mut probs[m as usize]);
        }
        m - (1 << bits)
    }

    #[inline(always)]
    fn reverse_tree(&mut self, probs: &mut [u16], bits: u32) -> u32 {
        let mut m = 1;
        let mut symbol = 0;
        for i in 0..bits {
            let bit = self.bit(&mut probs[m as usize]);
            m = (m << 1) | bit;
            symbol |= bit << i;
        }
        symbol
    }

    #[inline(always)]
    fn direct(&mut self, bits: u32) -> u32 {
        let mut result = 0;
        for _ in 0..bits {
            self.normalize();
            self.range >>= 1;
            let bit = u32::from(self.code >= self.range);
            if bit == 1 {
                self.code -= self.range;
            }
            result = (result << 1) | bit;
        }
        result
    }

    /// Whether the chunk's bytes were used exactly and the code ended at 0 (after the read
    /// the next bit would have made first).
    fn finished(&mut self) -> bool {
        self.normalize();
        self.at == self.data.len() && self.code == 0
    }
}

/// The LZMA decoder's state across the chunks of one LZMA2 stream.
pub(crate) struct Lzma2Decoder {
    probs: Option<Box<Probs>>,
    props: Option<Props>,
    state: State,
    reps: [u32; 4],
    /// Where the dictionary starts in the output (the last dictionary reset).
    dict_start: usize,
    /// Input bytes walked so far (for scan walk accounting on failure).
    pub(crate) read: usize,
}

impl Lzma2Decoder {
    pub(crate) fn new() -> Self {
        Self { probs: None, props: None, state: State::default(), reps: [0; 4], dict_start: 0, read: 0 }
    }

    /// Decodes the LZMA2 data at the start of `data`, appending to `out` (at most `limit`
    /// bytes in all, `over` bit 0 set where a chunk would take it past, bit 1 set where growing
    /// `out` failed); the bytes of `data` it took.
    #[allow(clippy::disallowed_methods)] // within the room made for the chunk before its writes (C17)
    pub(crate) fn decode(&mut self, data: &[u8], out: &mut Vec<u8>, limit: usize, over: &mut u8) -> Option<usize> {
        let mut at = 0;
        let mut first = true;
        // After a dictionary reset, an LZMA chunk must reset the state and give properties.
        let mut need_props = true;
        loop {
            let control = *data.get(at)?;
            at += 1;
            if control == 0 {
                self.read = at;
                return Some(at);
            }
            if first && control != 1 && control < 0xe0 {
                return None;
            }
            first = false;
            if control < 0x80 {
                if control > 2 {
                    return None;
                }
                let size = usize::from(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?])) + 1;
                at += 2;
                if control == 1 {
                    self.dict_start = out.len();
                    need_props = true;
                }
                let bytes = data.get(at..at + size)?;
                if out.len() + size > limit {
                    *over |= 1;
                    return None;
                }
                if crate::make_room(out, size).is_none() {
                    *over |= 2;
                    return None;
                }
                out.extend_from_slice(bytes);
                at += size;
                self.read = at;
                continue;
            }
            let unpacked = (usize::from(control & 0x1f) << 16)
                + usize::from(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]))
                + 1;
            let packed = usize::from(u16::from_be_bytes([*data.get(at + 2)?, *data.get(at + 3)?])) + 1;
            at += 4;
            let reset = (control >> 5) & 3;
            if reset == 3 {
                self.dict_start = out.len();
            }
            if reset >= 2 {
                self.props = Some(Props::from_byte(*data.get(at)?)?);
                at += 1;
                need_props = false;
            } else if need_props {
                return None;
            }
            let props = self.props?;
            if reset >= 1 {
                self.probs = Some(Probs::new(props));
                self.state = State::default();
                self.reps = [0; 4];
            }
            let model = self.probs.as_mut()?;
            let chunk = data.get(at..at + packed)?;
            at += packed;
            self.read = at;
            // Room for the whole chunk at once (at most 2 MiB): the symbols' writes then never
            // grow `out` (grown by doubling, it panicked past 1 GiB on 32-bit targets, C17).
            if out.len() + unpacked > limit {
                *over |= 1;
                return None;
            }
            if crate::make_room(out, unpacked).is_none() {
                *over |= 2;
                return None;
            }
            let end = out.len() + unpacked;
            let mut rc = RangeDecoder::new(chunk)?;
            decode_chunk(&mut rc, model, props, (&mut self.state, &mut self.reps), (out, self.dict_start, end))?;
            if !rc.finished() {
                return None;
            }
        }
    }
}

/// Decodes LZMA symbols until `out` reaches `end` bytes.
#[allow(clippy::too_many_lines)]
#[allow(clippy::disallowed_methods)] // within the room made for the chunk before its writes (C17)
fn decode_chunk(
    rc: &mut RangeDecoder<'_>,
    model: &mut Probs,
    props: Props,
    (state, reps): (&mut State, &mut [u32; 4]),
    (out, dict_start, end): (&mut Vec<u8>, usize, usize),
) -> Option<()> {
    let pos_mask = (1usize << props.pb) - 1;
    let lp_mask = (1usize << props.lp) - 1;
    while out.len() < end {
        let pos = out.len();
        // Positions count from the dictionary reset (the block's start).
        let pos_state = (pos - dict_start) & pos_mask;
        if rc.bit(&mut model.is_match[state.index()][pos_state]) == 0 {
            // A literal, coded in the context of the byte before and the position.
            let before = if pos > dict_start { out[pos - 1] } else { 0 };
            let ctx = ((((pos - dict_start) & lp_mask) << props.lc) + (usize::from(before) >> (8 - props.lc))) * 0x300;
            let lit = &mut model.literal[ctx..ctx + 0x300];
            let mut symbol = 1u32;
            if state.is_literal() {
                while symbol < 0x100 {
                    symbol = (symbol << 1) | rc.bit(&mut lit[symbol as usize]);
                }
            } else {
                // A matched literal: the byte at rep0 steers the probabilities until the
                // first difference.
                let distance = reps[0] as usize + 1;
                if distance > pos - dict_start {
                    return None;
                }
                let mut matched = u32::from(out[pos - distance]);
                let mut offset = 0x100;
                while symbol < 0x100 {
                    matched <<= 1;
                    let match_bit = matched & offset;
                    let bit = rc.bit(&mut lit[(offset + match_bit + symbol) as usize]);
                    symbol = (symbol << 1) | bit;
                    if bit == 0 {
                        offset &= !match_bit;
                    } else {
                        offset &= match_bit;
                    }
                }
            }
            out.push((symbol & 0xff) as u8);
            state.update_literal();
            continue;
        }
        let len;
        if rc.bit(&mut model.is_rep[state.index()]) == 0 {
            // A new distance.
            len = decode_len(rc, &mut model.match_len, pos_state);
            let len_state = len_to_pos_state(len);
            let slot = rc.tree(&mut model.pos_slot[len_state], 6);
            let distance = if slot < START_POS_MODEL_INDEX {
                slot
            } else {
                let direct = (slot >> 1) - 1;
                let base = (2 | (slot & 1)) << direct;
                if slot < END_POS_MODEL_INDEX {
                    let at = (base - slot) as usize;
                    base + rc.reverse_tree(&mut model.pos_special[at..], direct)
                } else {
                    let high = rc.direct(direct - ALIGN_BITS) << ALIGN_BITS;
                    let low = rc.reverse_tree(&mut model.pos_align, ALIGN_BITS);
                    base.wrapping_add(high).wrapping_add(low)
                }
            };
            if distance == u32::MAX {
                // The end marker: LZMA2 chunks have none.
                return None;
            }
            *reps = [distance, reps[0], reps[1], reps[2]];
            state.update_match();
        } else {
            if pos == dict_start {
                return None;
            }
            if rc.bit(&mut model.is_rep0[state.index()]) == 0 {
                if rc.bit(&mut model.is_rep0_long[state.index()][pos_state]) == 0 {
                    // A single byte at rep0.
                    let distance = reps[0] as usize + 1;
                    if distance > pos - dict_start {
                        return None;
                    }
                    out.push(out[pos - distance]);
                    state.update_short_rep();
                    continue;
                }
            } else {
                let distance;
                if rc.bit(&mut model.is_rep1[state.index()]) == 0 {
                    distance = reps[1];
                } else {
                    if rc.bit(&mut model.is_rep2[state.index()]) == 0 {
                        distance = reps[2];
                    } else {
                        distance = reps[3];
                        reps[3] = reps[2];
                    }
                    reps[2] = reps[1];
                }
                reps[1] = reps[0];
                reps[0] = distance;
            }
            len = decode_len(rc, &mut model.rep_len, pos_state);
            state.update_long_rep();
        }
        let distance = reps[0] as usize + 1;
        let len = len as usize;
        // Matches end inside their chunk.
        if distance > pos - dict_start || len > end - pos {
            return None;
        }
        copy_back(out, distance, len);
    }
    Some(())
}

/// Appends `len` bytes copied from `distance` back in `out` (the copy may overlap itself).
#[inline(always)]
#[allow(clippy::disallowed_methods)] // within the room made for the chunk before its writes (C17)
fn copy_back(out: &mut Vec<u8>, distance: usize, len: usize) {
    let start = out.len() - distance;
    if distance >= len {
        out.extend_from_within(start..start + len);
    } else {
        for i in 0..len {
            out.push(out[start + i]);
        }
    }
}

/// Decodes a match length.
#[inline(always)]
fn decode_len(rc: &mut RangeDecoder<'_>, probs: &mut crate::lzma::LenProbs, pos_state: usize) -> u32 {
    if rc.bit(&mut probs.choice) == 0 {
        MATCH_LEN_MIN + rc.tree(&mut probs.low[pos_state], 3)
    } else if rc.bit(&mut probs.choice2) == 0 {
        MATCH_LEN_MIN + LEN_LOW_SYMBOLS + rc.tree(&mut probs.mid[pos_state], 3)
    } else {
        MATCH_LEN_MIN + LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS + rc.tree(&mut probs.high, 8)
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::{RangeDecoder, TOP};

    pub(crate) fn range_decoder_check(
        data: &[u8],
        prob0: u16,
        direct_bits: u32,
    ) -> Option<(u16, u32, u32, bool)> {
        let mut rc = RangeDecoder::new(data)?;
        let mut prob = prob0;
        let b = rc.bit(&mut prob);
        let d = rc.direct(direct_bits);
        rc.normalize();
        let range = rc.range;
        let finished = rc.finished();
        assert!(b <= 1);
        assert!(range >= TOP);
        Some((prob, d, range, finished))
    }
}
