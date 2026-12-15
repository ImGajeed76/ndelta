//! Compressed blocks: the literals section, the sequences section, and executing the
//! sequences (literal runs and matches into the frame's output).

use alloc::vec::Vec;

use crate::bits::Container;
use crate::{Error, Fail, fse, grow, huffman};

/// Literal lengths' codes from 16: (baseline, extra bits).
const LL_CODES: [(u32, u32); 20] = [
    (16, 1), (18, 1), (20, 1), (22, 1), (24, 2), (28, 2), (32, 3), (40, 3), (48, 4), (64, 6),
    (128, 7), (256, 8), (512, 9), (1024, 10), (2048, 11), (4096, 12), (8192, 13), (16384, 14),
    (32768, 15), (65536, 16),
];
/// Match lengths' codes from 32: (baseline, extra bits).
const ML_CODES: [(u32, u32); 21] = [
    (35, 1), (37, 1), (39, 1), (41, 1), (43, 2), (47, 2), (51, 3), (59, 3), (67, 4), (83, 4),
    (99, 5), (131, 7), (259, 8), (515, 9), (1027, 10), (2051, 11), (4099, 12), (8195, 13),
    (16387, 14), (32771, 15), (65539, 16),
];

const MAX_LL: usize = 35;
const MAX_ML: usize = 52;
const MAX_OF: usize = 31;

/// What a frame's blocks carry over: the last Huffman and sequence tables, repeat offsets.
pub(crate) struct State {
    huffman: Option<huffman::Table>,
    ll: Option<SeqTable>,
    of: Option<SeqTable>,
    ml: Option<SeqTable>,
    reps: [usize; 3],
    pub(crate) literals: Vec<u8>,
    /// Output scratch zeroed past decoded bytes on a failed compressed block (without `WILD`).
    pub(crate) zeroed: usize,
    /// The block's sequences (literal length, match length, offset), kept when `record`.
    #[cfg_attr(not(any(test, ndelta_research)), allow(dead_code))] // read by the research walk only
    pub(crate) seqs: Vec<(u32, u32, usize)>,
    pub(crate) record: bool,
}

impl State {
    pub(crate) fn new() -> Self {
        Self { huffman: None, ll: None, of: None, ml: None, reps: [1, 4, 8], literals: Vec::new(), zeroed: 0, seqs: Vec::new(), record: false }
    }

    /// Decodes the compressed block `body`, appending to `out` (whose frame starts at
    /// `start`), at most `limit` bytes in all, at most `block_max` from this block.
    pub(crate) fn decode_block(
        &mut self,
        body: &[u8],
        out: &mut Vec<u8>,
        start: usize,
        limit: usize,
        block_max: usize,
    ) -> Result<(), Fail> {
        self.zeroed = 0;
        let used = self.read_literals(body)?;
        let block_start = out.len();
        self.sequences(&body[used..], out, start, limit, block_max)?;
        if out.len() - block_start > block_max {
            return Err(Error::Corrupt.into());
        }
        Ok(())
    }

    /// Reads the literals section into `self.literals`; returns its size.
    #[allow(clippy::disallowed_methods)] // one block's literals: 128 KiB at most
    fn read_literals(&mut self, body: &[u8]) -> Result<usize, Error> {
        self.literals.clear();
        let b0 = *body.first().ok_or(Error::Truncated)?;
        let kind = b0 & 3;
        let format = (b0 >> 2) & 3;
        let byte = |k: usize| body.get(k).map(|&b| usize::from(b)).ok_or(Error::Truncated);
        if kind < 2 {
            let (size, header) = match format {
                0 | 2 => (usize::from(b0 >> 3), 1),
                1 => (usize::from(b0 >> 4) | byte(1)? << 4, 2),
                _ => (usize::from(b0 >> 4) | byte(1)? << 4 | byte(2)? << 12, 3),
            };
            if size > crate::BLOCK_MAX {
                return Err(Error::Corrupt);
            }
            if kind == 0 {
                let raw = body.get(header..header + size).ok_or(Error::Truncated)?;
                self.literals.extend_from_slice(raw);
                return Ok(header + size);
            }
            let b = *body.get(header).ok_or(Error::Truncated)?;
            self.literals.resize(size, b);
            return Ok(header + 1);
        }
        let (header, field) = match format {
            0 | 1 => (3, 10),
            2 => (4, 14),
            _ => (5, 18),
        };
        let mut v = 0u64;
        for k in (0..header).rev() {
            v = v << 8 | byte(k)? as u64;
        }
        let size = ((v >> 4) & ((1 << field) - 1)) as usize;
        let compressed = ((v >> (4 + field)) & ((1 << field) - 1)) as usize;
        if size > crate::BLOCK_MAX {
            return Err(Error::Corrupt);
        }
        let data = body.get(header..header + compressed).ok_or(Error::Truncated)?;
        let four = format != 0;
        let streams = if kind == 2 {
            let (table, used) = huffman::Table::read(data)?;
            self.huffman = Some(table);
            &data[used..]
        } else {
            data
        };
        let table = self.huffman.as_ref().ok_or(Error::Corrupt)?;
        table.decode(streams, size, four, &mut self.literals)?;
        Ok(header + compressed)
    }

    /// Reads one sequence table description (mode `mode`) at the start of `data` into `slot`,
    /// with `value` giving each code's baseline and extra bits.
    fn table(
        slot: &mut Option<SeqTable>,
        mode: u8,
        data: &[u8],
        default: (&[i16], u32),
        (max_symbol, max_log): (usize, u32),
        value: fn(usize) -> (u32, u8),
    ) -> Result<usize, Error> {
        let (table, used) = match mode {
            0 => (fse::Table::new(default.0, default.1)?, 0),
            1 => {
                let symbol = *data.first().ok_or(Error::Truncated)?;
                if usize::from(symbol) > max_symbol {
                    return Err(Error::Corrupt);
                }
                (fse::Table::rle(symbol), 1)
            }
            2 => fse::Table::read(data, max_symbol, max_log)?,
            _ => return if slot.is_some() { Ok(0) } else { Err(Error::Corrupt) },
        };
        *slot = Some(SeqTable::new(&table, value));
        Ok(used)
    }

    /// Decodes the sequences section `data` and executes each sequence as it comes (at most
    /// `block_max` bytes).
    #[allow(clippy::disallowed_methods)] // within the room `make_room` made just before; one block's sequences (128 KiB at most)
    fn sequences(&mut self, data: &[u8], out: &mut Vec<u8>, start: usize, limit: usize, block_max: usize) -> Result<(), Fail> {
        let byte = |k: usize| data.get(k).map(|&b| usize::from(b)).ok_or(Error::Truncated);
        let b0 = byte(0)?;
        let (count, mut at) = match b0 {
            0 => (0, 1),
            1..128 => (b0, 1),
            128..255 => ((b0 - 128) << 8 | byte(1)?, 2),
            _ => ((byte(1)? | byte(2)? << 8) + 0x7F00, 3),
        };
        if count == 0 {
            if at != data.len() {
                return Err(Error::Corrupt.into());
            }
            grow(out, self.literals.len(), limit)?;
            crate::make_room(out, self.literals.len()).ok_or(Fail::Oom)?;
            out.extend_from_slice(&self.literals);
            return Ok(());
        }
        let modes = byte(at)? as u8;
        at += 1;
        if modes & 3 != 0 {
            return Err(Error::Corrupt.into());
        }
        at += Self::table(&mut self.ll, modes >> 6, &data[at..], (&fse::LL_DEFAULT, 6), (MAX_LL, 9), ll_value)?;
        at += Self::table(&mut self.of, (modes >> 4) & 3, &data[at..], (&fse::OF_DEFAULT, 5), (MAX_OF, 8), of_value)?;
        at += Self::table(&mut self.ml, (modes >> 2) & 3, &data[at..], (&fse::ML_DEFAULT, 6), (MAX_ML, 9), ml_value)?;
        let (Some(ll), Some(of), Some(ml)) = (&self.ll, &self.of, &self.ml) else {
            return Err(Error::Corrupt.into());
        };
        let mut bits = Container::new(data.get(at..).ok_or(Error::Truncated)?)?;
        let mut ll_state = bits.read(ll.log) as usize;
        let mut of_state = bits.read(of.log) as usize;
        let mut ml_state = bits.read(ml.log) as usize;
        bits.refill();
        self.seqs.clear();
        let (ll, of, ml) = (&ll.states[..], &of.states[..], &ml.states[..]);
        let mut reps = self.reps;
        // Room for the block, and slack: copies go sixteen bytes at a time and are cut off.
        let lit_len = self.literals.len();
        let base = out.len();
        let max_end = base + block_max.min(limit.saturating_sub(base));
        // A guess at the block's size (blocks are often much smaller than the largest), widened
        // when a sequence needs more: zeroing the room costs time.
        let mut end = (base + lit_len + count * 32 + 4096).min(max_end);
        // Room made as `resize` would, but fallibly: once a block (C17).
        crate::make_room(out, end + WILD - base).ok_or(Fail::Oom)?;
        self.literals.resize(lit_len + WILD, 0);
        out.resize(end + WILD, 0);
        let mut at = base;
        let done: Result<(), Fail> = 'seq: {
            let mut lit = 0usize;
            for k in 0..count {
                // The states index tables of their size (`log` bits, bases below it), so these
                // never miss; the codes were checked when the tables were read.
                let (l, o, m) = (ll[ll_state & (ll.len() - 1)], of[of_state & (of.len() - 1)], ml[ml_state & (ml.len() - 1)]);
                let offset_value = u64::from(o.value) + bits.read(u32::from(o.extra));
                let match_len = m.value as usize + bits.read(u32::from(m.extra)) as usize;
                bits.refill();
                let lit_run = l.value as usize + bits.read(u32::from(l.extra)) as usize;
                let offset = match repeat_offset(&mut reps, offset_value, lit_run) {
                    Ok(v) => v,
                    Err(e) => break 'seq Err(e.into()),
                };
                if k + 1 < count {
                    ll_state = usize::from(l.next) + bits.read(u32::from(l.bits)) as usize;
                    ml_state = usize::from(m.next) + bits.read(u32::from(m.bits)) as usize;
                    of_state = usize::from(o.next) + bits.read(u32::from(o.bits)) as usize;
                }
                bits.refill();
                if self.record {
                    self.seqs.push((lit_run as u32, match_len as u32, offset));
                }
                if lit_run > lit_len - lit {
                    break 'seq Err(Error::Corrupt.into());
                }
                if lit_run + match_len > end - at {
                    end = match widen(out, base, end, at + lit_run + match_len, max_end, limit) {
                        Ok(v) => v,
                        Err(e) => break 'seq Err(e),
                    };
                }
                at = match copy_sequence(&self.literals, lit, lit_run, out, at, start, offset, match_len) {
                    Ok(v) => v,
                    Err(e) => break 'seq Err(e.into()),
                };
                lit += lit_run;
            }
            self.reps = reps;
            if !bits.finished() {
                break 'seq Err(Error::Corrupt.into());
            }
            let rest = lit_len - lit;
            if rest > end - at && let Err(e) = widen(out, base, end, at + rest, max_end, limit) {
                break 'seq Err(e);
            }
            out[at..at + rest].copy_from_slice(&self.literals[lit..lit_len]);
            at += rest;
            Ok(())
        };
        self.literals.truncate(lit_len);
        if done.is_err() {
            self.zeroed = end - at;
        }
        out.truncate(at);
        done
    }

}

/// A decoding table of sequence codes: per state the code's baseline and extra bits, and
/// the next state's base and bits (as libzstd's `ZSTD_seqSymbol`).
#[derive(Clone, Debug)]
pub(crate) struct SeqTable {
    log: u32,
    states: Vec<SeqEntry>,
}

#[derive(Clone, Copy, Debug)]
struct SeqEntry {
    value: u32,
    extra: u8,
    bits: u8,
    next: u16,
}

impl SeqTable {
    fn new(t: &fse::Table, value: fn(usize) -> (u32, u8)) -> Self {
        let states = t
            .states
            .iter()
            .map(|e| {
                let (value, extra) = value(usize::from(e.symbol));
                SeqEntry { value, extra, bits: e.bits, next: e.base }
            })
            .collect();
        Self { log: t.log, states }
    }
}

/// Literal length code `c` (at most [`MAX_LL`]): baseline and extra bits.
fn ll_value(c: usize) -> (u32, u8) {
    if c < 16 { (c as u32, 0) } else { (LL_CODES[c - 16].0, LL_CODES[c - 16].1 as u8) }
}

/// Match length code `c` (at most [`MAX_ML`]).
fn ml_value(c: usize) -> (u32, u8) {
    if c < 32 { (c as u32 + 3, 0) } else { (ML_CODES[c - 32].0, ML_CODES[c - 32].1 as u8) }
}

/// Offset code `c` (at most [`MAX_OF`]): the offset value is `1 << c` plus `c` bits.
fn of_value(c: usize) -> (u32, u8) {
    (1 << c, c as u8)
}

/// Bytes copied past the end of a run at most (sixteen at a time), as slack in the buffers.
const WILD: usize = 32;

/// Makes room in `out` for the output of a block starting at `base` up to `needed`, at least
/// twice the room up to `end` (at most `max_end`, else the block is corrupt or over `limit`);
/// returns the new end of the room.
#[cold]
#[inline(never)]
#[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
fn widen(out: &mut Vec<u8>, base: usize, end: usize, needed: usize, max_end: usize, limit: usize) -> Result<usize, Fail> {
    if needed > max_end {
        return Err(if needed > limit { Error::TooLarge } else { Error::Corrupt }.into());
    }
    let end = max_end.min(needed.max(base + 2 * (end - base)));
    let more = end + WILD - out.len();
    crate::make_room(out, more).ok_or(Fail::Oom)?;
    out.resize(end + WILD, 0);
    Ok(end)
}

/// Writes `run` literals from `literals[lit..]` and then a match of `len` bytes from `offset`
/// back to `out[at..]` (whose frame starts at `start`), sixteen bytes at a time into slack
/// past them; returns where the sequence ends.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn copy_sequence(literals: &[u8], lit: usize, run: usize, out: &mut [u8], mut at: usize, start: usize, offset: usize, len: usize) -> Result<usize, Error> {
    if run <= 16 {
        out[at..at + 16].copy_from_slice(&literals[lit..lit + 16]);
    } else {
        out[at..at + run].copy_from_slice(&literals[lit..lit + run]);
    }
    at += run;
    let from = (at - start).checked_sub(offset).ok_or(Error::Corrupt)? + start;
    if offset >= 16 {
        // Sixteen at a time never reads what this copy writes.
        let mut k = 0;
        while k < len {
            out.copy_within(from + k..from + k + 16, at + k);
            k += 16;
        }
    } else {
        // The first bytes one at a time (they overlap what they read), then sixteen at a time
        // from a multiple of the offset at least sixteen back: the same pattern.
        let first = len.min(16);
        for k in 0..first {
            out[at + k] = out[from + k];
        }
        let back = offset * 16usize.div_ceil(offset);
        let mut k = first;
        while k < len {
            out.copy_within(at + k - back..at + k - back + 16, at + k);
            k += 16;
        }
    }
    Ok(at + len)
}

/// The match offset of `offset_value` after `lit_len` literals, updating the repeats `r`.
#[inline(always)]
fn repeat_offset(r: &mut [usize; 3], offset_value: u64, lit_len: usize) -> Result<usize, Error> {
    if offset_value > 3 {
        let offset = usize::try_from(offset_value - 3).map_err(|_| Error::Corrupt)?;
        *r = [offset, r[0], r[1]];
        return Ok(offset);
    }
    // Repeat 1–3, shifted by one after no literals (the third then meaning the first − 1).
    let index = offset_value as usize - 1 + usize::from(lit_len == 0);
    let offset = match index {
        0 => return Ok(r[0]),
        1 => r[1],
        2 => r[2],
        _ => r[0].checked_sub(1).ok_or(Error::Corrupt)?,
    };
    if offset == 0 {
        return Err(Error::Corrupt);
    }
    *r = match index {
        1 => [offset, r[0], r[2]],
        _ => [offset, r[0], r[1]],
    };
    Ok(offset)
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::Error;

    pub(crate) const MAX_LL: usize = super::MAX_LL;
    pub(crate) const MAX_ML: usize = super::MAX_ML;
    pub(crate) const MAX_OF: usize = super::MAX_OF;
    pub(crate) const WILD: usize = super::WILD;

    pub(crate) fn ll_value(c: usize) -> (u32, u8) {
        super::ll_value(c)
    }

    pub(crate) fn ml_value(c: usize) -> (u32, u8) {
        super::ml_value(c)
    }

    pub(crate) fn of_value(c: usize) -> (u32, u8) {
        super::of_value(c)
    }

    pub(crate) fn repeat_offset(r: &mut [usize; 3], offset_value: u64, lit_len: usize) -> Result<usize, Error> {
        super::repeat_offset(r, offset_value, lit_len)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn copy_sequence(
        literals: &[u8],
        lit: usize,
        run: usize,
        out: &mut [u8],
        at: usize,
        start: usize,
        offset: usize,
        len: usize,
    ) -> Result<usize, Error> {
        super::copy_sequence(literals, lit, run, out, at, start, offset, len)
    }
}
