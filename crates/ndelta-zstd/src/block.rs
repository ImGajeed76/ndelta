//! Compressed blocks: the literals section, the sequences section, and executing the
//! sequences (literal runs and matches into the frame's output).

use alloc::vec::Vec;

use crate::bits::Container;
use crate::{Error, fse, grow, huffman};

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
    ll: Option<fse::Table>,
    of: Option<fse::Table>,
    ml: Option<fse::Table>,
    reps: [usize; 3],
    literals: Vec<u8>,
    /// The block's sequences: literal length, match length, offset.
    pub(crate) seqs: Vec<(u32, u32, usize)>,
}

impl State {
    pub(crate) fn new() -> Self {
        Self { huffman: None, ll: None, of: None, ml: None, reps: [1, 4, 8], literals: Vec::new(), seqs: Vec::new() }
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
    ) -> Result<(), Error> {
        let used = self.read_literals(body)?;
        let block_start = out.len();
        self.sequences(&body[used..], out, start, limit)?;
        if out.len() - block_start > block_max {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Reads the literals section into `self.literals`; returns its size.
    fn read_literals(&mut self, body: &[u8]) -> Result<usize, Error> {
        let b0 = *body.first().ok_or(Error::Truncated)?;
        let kind = b0 & 3;
        let format = (b0 >> 2) & 3;
        let byte = |k: usize| body.get(k).map(|&b| usize::from(b)).ok_or(Error::Truncated);
        self.literals.clear();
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

    /// Reads one sequence table description (mode `mode`) at the start of `data` into `slot`.
    fn table(
        slot: &mut Option<fse::Table>,
        mode: u8,
        data: &[u8],
        default: (&[i16], u32),
        (max_symbol, max_log): (usize, u32),
    ) -> Result<usize, Error> {
        match mode {
            0 => {
                *slot = Some(fse::Table::new(default.0, default.1)?);
                Ok(0)
            }
            1 => {
                let symbol = *data.first().ok_or(Error::Truncated)?;
                if usize::from(symbol) > max_symbol {
                    return Err(Error::Corrupt);
                }
                *slot = Some(fse::Table::rle(symbol));
                Ok(1)
            }
            2 => {
                let (table, used) = fse::Table::read(data, max_symbol, max_log)?;
                *slot = Some(table);
                Ok(used)
            }
            _ => {
                if slot.is_none() {
                    return Err(Error::Corrupt);
                }
                Ok(0)
            }
        }
    }

    /// Decodes the sequences section `data` and executes it.
    fn sequences(&mut self, data: &[u8], out: &mut Vec<u8>, start: usize, limit: usize) -> Result<(), Error> {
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
                return Err(Error::Corrupt);
            }
            grow(out, self.literals.len(), limit)?;
            out.extend_from_slice(&self.literals);
            return Ok(());
        }
        let modes = byte(at)? as u8;
        at += 1;
        if modes & 3 != 0 {
            return Err(Error::Corrupt);
        }
        at += Self::table(&mut self.ll, modes >> 6, &data[at..], (&fse::LL_DEFAULT, 6), (MAX_LL, 9))?;
        at += Self::table(&mut self.of, (modes >> 4) & 3, &data[at..], (&fse::OF_DEFAULT, 5), (MAX_OF, 8))?;
        at += Self::table(&mut self.ml, (modes >> 2) & 3, &data[at..], (&fse::ML_DEFAULT, 6), (MAX_ML, 9))?;
        let (Some(ll), Some(of), Some(ml)) = (&self.ll, &self.of, &self.ml) else {
            return Err(Error::Corrupt);
        };
        let mut bits = Container::new(data.get(at..).ok_or(Error::Truncated)?)?;
        let mut ll_state = fse::State::new(ll, &mut bits);
        let mut of_state = fse::State::new(of, &mut bits);
        let mut ml_state = fse::State::new(ml, &mut bits);
        bits.refill();
        self.seqs.clear();
        let mut total = self.literals.len();
        for k in 0..count {
            let of_code = u32::from(of_state.symbol());
            let ll_code = usize::from(ll_state.symbol());
            let ml_code = usize::from(ml_state.symbol());
            if of_code > MAX_OF as u32 || ll_code > MAX_LL || ml_code > MAX_ML {
                return Err(Error::Corrupt);
            }
            let offset_value = (1u64 << of_code) + bits.read(of_code);
            bits.refill();
            let match_len = if ml_code < 32 {
                ml_code + 3
            } else {
                let (base, extra) = ML_CODES[ml_code - 32];
                base as usize + bits.read(extra) as usize
            };
            let lit_len = if ll_code < 16 {
                ll_code
            } else {
                let (base, extra) = LL_CODES[ll_code - 16];
                base as usize + bits.read(extra) as usize
            };
            let offset = repeat_offset(&mut self.reps, offset_value, lit_len)?;
            bits.refill();
            if k + 1 < count {
                ll_state.update(&mut bits);
                ml_state.update(&mut bits);
                of_state.update(&mut bits);
                bits.refill();
            }
            total += match_len;
            self.seqs.push((lit_len as u32, match_len as u32, offset));
        }
        if !bits.finished() {
            return Err(Error::Corrupt);
        }
        grow(out, total, limit)?;
        execute(&self.seqs, &mut self.literals, out, start, total)
    }

}

/// Bytes copied past the end of a run at most (sixteen at a time), as slack in the buffers.
const WILD: usize = 32;

/// Appends the literal runs and matches of `seqs` (`total` bytes in all) to `out`, whose frame
/// starts at `start`: copies go sixteen bytes at a time into slack that is cut off at the end.
fn execute(seqs: &[(u32, u32, usize)], literals: &mut Vec<u8>, out: &mut Vec<u8>, start: usize, total: usize) -> Result<(), Error> {
    let lit_len = literals.len();
    literals.resize(lit_len + WILD, 0);
    let mut at = out.len();
    let end = at + total;
    out.resize(end + WILD, 0);
    let mut lit = 0usize;
    for &(ll, ml, offset) in seqs {
        let (ll, ml) = (ll as usize, ml as usize);
        if lit + ll > lit_len {
            return Err(Error::Corrupt);
        }
        if ll <= 16 {
            out[at..at + 16].copy_from_slice(&literals[lit..lit + 16]);
        } else {
            out[at..at + ll].copy_from_slice(&literals[lit..lit + ll]);
        }
        at += ll;
        lit += ll;
        let from = (at - start).checked_sub(offset).ok_or(Error::Corrupt)? + start;
        if offset >= 16 {
            // Sixteen at a time never reads what this copy writes.
            let mut k = 0;
            while k < ml {
                out.copy_within(from + k..from + k + 16, at + k);
                k += 16;
            }
        } else {
            for k in 0..ml {
                out[at + k] = out[from + k];
            }
        }
        at += ml;
    }
    let rest = lit_len - lit;
    out[at..at + rest].copy_from_slice(&literals[lit..lit_len]);
    at += rest;
    literals.truncate(lit_len);
    out.truncate(at);
    if at != end {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// The match offset of `offset_value` after `lit_len` literals, updating the repeats `r`.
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
