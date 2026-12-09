//! Huffman-coded literals: the tree description (weights, FSE-compressed or four bits each),
//! the decoding table, and streams of one or four parts.

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::bits::{Backward, Container};
use crate::fse;

/// Longest code.
const MAX_BITS: u32 = 11;

/// A decoding table indexed by the next `bits` bits: (symbol, code length).
#[derive(Clone, Debug)]
pub(crate) struct Table {
    bits: u32,
    entries: Vec<(u8, u8)>,
}

impl Table {
    /// Reads a tree description at the start of `data`; returns the table and the bytes taken.
    #[allow(clippy::disallowed_methods)] // 256 weights and a table of 2^11 at most
    pub(crate) fn read(data: &[u8]) -> Result<(Self, usize), Error> {
        let header = usize::from(*data.first().ok_or(Error::Truncated)?);
        let mut weights: Vec<u8> = Vec::with_capacity(256);
        let used = if header >= 128 {
            let count = header - 127;
            let packed = data.get(1..1 + count.div_ceil(2)).ok_or(Error::Truncated)?;
            for k in 0..count {
                let b = packed[k / 2];
                weights.push(if k % 2 == 0 { b >> 4 } else { b & 15 });
            }
            1 + count.div_ceil(2)
        } else {
            let body = data.get(1..1 + header).ok_or(Error::Truncated)?;
            let (table, taken) = fse::Table::read(body, 255, 6)?;
            let mut bits = Backward::new(body.get(taken..).ok_or(Error::Truncated)?)?;
            let mut s1 = fse::State::new(&table, &mut bits);
            let mut s2 = fse::State::new(&table, &mut bits);
            // Two states take turns; when the bits run out, the other state's symbol ends it.
            loop {
                if weights.len() >= 255 {
                    return Err(Error::Corrupt);
                }
                weights.push(s1.symbol());
                s1.update(&mut bits);
                if bits.overflowed() {
                    weights.push(s2.symbol());
                    break;
                }
                if weights.len() >= 255 {
                    return Err(Error::Corrupt);
                }
                weights.push(s2.symbol());
                s2.update(&mut bits);
                if bits.overflowed() {
                    weights.push(s1.symbol());
                    break;
                }
            }
            1 + header
        };
        Ok((Self::from_weights(&mut weights)?, used))
    }

    /// The table of `weights` (the last symbol's implied).
    #[allow(clippy::disallowed_methods)] // 256 weights and a table of 2^11 at most
    fn from_weights(weights: &mut Vec<u8>) -> Result<Self, Error> {
        if weights.iter().any(|&w| u32::from(w) > MAX_BITS) {
            return Err(Error::Corrupt);
        }
        let total: u32 = weights.iter().filter(|&&w| w > 0).map(|&w| 1u32 << (w - 1)).sum();
        if total == 0 {
            return Err(Error::Corrupt);
        }
        let bits = total.ilog2() + 1;
        if bits > MAX_BITS {
            return Err(Error::Corrupt);
        }
        let rest = (1u32 << bits) - total;
        if !rest.is_power_of_two() {
            return Err(Error::Corrupt);
        }
        weights.push(rest.ilog2() as u8 + 1);
        if weights.len() > 256 {
            return Err(Error::Corrupt);
        }
        // Symbols of weight w take 2^(w-1) entries each, the lowest weights first.
        let mut start = [0usize; MAX_BITS as usize + 2];
        let mut count = [0usize; MAX_BITS as usize + 2];
        for &w in weights.iter() {
            count[usize::from(w)] += 1;
        }
        let mut next = 0;
        for w in 1..=bits as usize {
            start[w] = next;
            next += count[w] << (w - 1);
        }
        let mut entries = vec![(0u8, 0u8); 1 << bits];
        for (symbol, &w) in weights.iter().enumerate() {
            if w == 0 {
                continue;
            }
            let w = usize::from(w);
            let len = 1usize << (w - 1);
            let entry = (symbol as u8, (bits as usize + 1 - w) as u8);
            entries[start[w]..start[w] + len].fill(entry);
            start[w] += len;
        }
        Ok(Self { bits, entries })
    }

    /// Decodes `out.len()` symbols from the stream `data`, which they must use up exactly.
    fn decode_stream(&self, data: &[u8], out: &mut [u8]) -> Result<(), Error> {
        let mut r = Container::new(data)?;
        let mut parts = [out];
        self.run(core::slice::from_mut(&mut r), &mut parts);
        if r.finished() { Ok(()) } else { Err(Error::Corrupt) }
    }

    /// Decodes the symbols of `parts[k]` from `readers[k]`: the streams in turn, four symbols
    /// each per refill (four codes of at most eleven bits fit the 57 bits a refill gives),
    /// for as long as all have symbols left (the last part is shortest), then the rest.
    #[inline(always)]
    fn run<const N: usize>(&self, readers: &mut [Container<'_>], parts: &mut [&mut [u8]; N]) {
        let entries = &self.entries[..];
        let mask = entries.len() - 1;
        let bits = self.bits;
        let last = parts[N - 1].len();
        let mut i = 0;
        while i + 4 <= last {
            for (r, p) in readers.iter_mut().zip(parts.iter_mut()) {
                r.refill();
                for slot in &mut p[i..i + 4] {
                    let (symbol, n) = entries[r.peek(bits) & mask];
                    r.skip(u32::from(n));
                    *slot = symbol;
                }
            }
            i += 4;
        }
        for (r, p) in readers.iter_mut().zip(parts.iter_mut()) {
            for slot in &mut p[i..] {
                r.refill();
                let (symbol, n) = entries[r.peek(bits) & mask];
                r.skip(u32::from(n));
                *slot = symbol;
            }
        }
    }

    /// Decodes `size` literals from `data`, in one stream or in four (after a jump table).
    #[allow(clippy::disallowed_methods)] // one block's literals: 128 KiB at most (`size`, checked by the caller)
    pub(crate) fn decode(&self, data: &[u8], size: usize, four: bool, out: &mut Vec<u8>) -> Result<(), Error> {
        let start = out.len();
        out.resize(start + size, 0);
        if !four {
            return self.decode_stream(data, &mut out[start..]);
        }
        let jump = data.get(..6).ok_or(Error::Corrupt)?;
        let len = |k: usize| usize::from(u16::from_le_bytes([jump[2 * k], jump[2 * k + 1]]));
        let (a, b, c) = (len(0), len(1), len(2));
        if data.len() < 6 + a + b + c {
            return Err(Error::Corrupt);
        }
        let part = size.div_ceil(4);
        size.checked_sub(3 * part).ok_or(Error::Corrupt)?;
        let streams = [&data[6..6 + a], &data[6 + a..6 + a + b], &data[6 + a + b..6 + a + b + c], &data[6 + a + b + c..]];
        let mut readers = [Container::new(streams[0])?, Container::new(streams[1])?, Container::new(streams[2])?, Container::new(streams[3])?];
        let (first, rest) = out[start..].split_at_mut(part);
        let (second, rest) = rest.split_at_mut(part);
        let (third, fourth) = rest.split_at_mut(part);
        self.run(&mut readers, &mut [first, second, third, fourth]);
        if readers.iter().all(Container::finished) { Ok(()) } else { Err(Error::Corrupt) }
    }
}
