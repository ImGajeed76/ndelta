//! Finite State Entropy tables: their description (normalized counts), the decoding table
//! built from it, and the predefined distributions of sequences.

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::bits::Forward;

/// One state of a decoding table: its symbol, the bits to read, and the next state's base.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Entry {
    pub(crate) symbol: u8,
    pub(crate) bits: u8,
    pub(crate) base: u16,
}

/// A decoding table of `1 << log` states.
#[derive(Clone, Debug)]
pub(crate) struct Table {
    pub(crate) log: u32,
    pub(crate) states: Vec<Entry>,
}

impl Table {
    /// Builds the table of normalized `counts` (−1: less than one) of accuracy `log`.
    #[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
    pub(crate) fn new(counts: &[i16], log: u32) -> Result<Self, Error> {
        let size = 1usize << log;
        let mut states = vec![Entry::default(); size];
        let mut next = vec![0u32; counts.len()];
        let mut high = size - 1;
        for (s, &c) in counts.iter().enumerate() {
            if c == -1 {
                states[high].symbol = s as u8;
                high = high.wrapping_sub(1);
                next[s] = 1;
            } else {
                next[s] = u32::try_from(c).map_err(|_| Error::Corrupt)?;
            }
        }
        let step = (size >> 1) + (size >> 3) + 3;
        let mask = size - 1;
        let mut pos = 0;
        for (s, &c) in counts.iter().enumerate() {
            for _ in 0..c.max(0) {
                states[pos].symbol = s as u8;
                loop {
                    pos = (pos + step) & mask;
                    if pos <= high || high == usize::MAX {
                        break;
                    }
                }
            }
        }
        if pos != 0 {
            return Err(Error::Corrupt);
        }
        for e in &mut states {
            let s = usize::from(e.symbol);
            let n = next[s];
            next[s] += 1;
            let bits = log - n.ilog2();
            e.bits = bits as u8;
            e.base = ((n << bits) - size as u32) as u16;
        }
        Ok(Self { log, states })
    }

    /// A table of one symbol (RLE mode).
    pub(crate) fn rle(symbol: u8) -> Self {
        Self { log: 0, states: vec![Entry { symbol, bits: 0, base: 0 }] }
    }

    /// Reads a table description at the start of `data` with symbols up to `max_symbol` and an
    /// accuracy of at most `max_log`; returns the table and the bytes it took.
    #[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
    pub(crate) fn read(data: &[u8], max_symbol: usize, max_log: u32) -> Result<(Self, usize), Error> {
        let mut r = Forward::new(data);
        if data.is_empty() {
            return Err(Error::Truncated);
        }
        let log = r.peek(4) + 5;
        r.skip(4);
        if log > max_log {
            return Err(Error::Corrupt);
        }
        let mut counts: Vec<i16> = Vec::with_capacity(max_symbol + 1);
        let mut remaining = (1i32 << log) + 1;
        let mut threshold = 1i32 << log;
        let mut bits = log + 1;
        let mut previous_zero = false;
        while remaining > 1 {
            if r.bytes() > data.len() {
                return Err(Error::Truncated);
            }
            if previous_zero {
                // Repeat flags: runs of zero counts, three at a time (`11`) and up to two more.
                let mut zeros = 0;
                loop {
                    let flag = r.peek(2);
                    r.skip(2);
                    zeros += flag as usize;
                    if flag != 3 {
                        break;
                    }
                    if r.bytes() > data.len() {
                        return Err(Error::Truncated);
                    }
                }
                if counts.len() + zeros > max_symbol + 1 {
                    return Err(Error::Corrupt);
                }
                counts.resize(counts.len() + zeros, 0);
            }
            if counts.len() > max_symbol {
                return Err(Error::Corrupt);
            }
            let max = 2 * threshold - 1 - remaining;
            let low = r.peek(bits - 1).cast_signed();
            let value = if low < max {
                r.skip(bits - 1);
                low
            } else {
                let v = r.peek(bits).cast_signed();
                r.skip(bits);
                if v >= threshold { v - max } else { v }
            };
            let count = value - 1;
            remaining -= count.abs();
            if remaining < 1 {
                return Err(Error::Corrupt);
            }
            counts.push(count as i16);
            previous_zero = count == 0;
            while remaining < threshold && threshold > 1 {
                bits -= 1;
                threshold >>= 1;
            }
        }
        if remaining != 1 || r.bytes() > data.len() {
            return Err(Error::Corrupt);
        }
        Ok((Self::new(&counts, log)?, r.bytes()))
    }
}

/// A backward bit reader states read from.
pub(crate) trait Bits {
    fn read(&mut self, n: u32) -> u64;
}

impl Bits for crate::bits::Backward<'_> {
    #[inline(always)]
    fn read(&mut self, n: u32) -> u64 {
        crate::bits::Backward::read(self, n)
    }
}

impl Bits for crate::bits::Container<'_> {
    #[inline(always)]
    fn read(&mut self, n: u32) -> u64 {
        crate::bits::Container::read(self, n)
    }
}

/// A decoder state in a table.
pub(crate) struct State<'t> {
    table: &'t Table,
    state: usize,
}

impl<'t> State<'t> {
    pub(crate) fn new(table: &'t Table, bits: &mut impl Bits) -> Self {
        Self { table, state: bits.read(table.log) as usize }
    }

    #[inline(always)]
    pub(crate) fn symbol(&self) -> u8 {
        self.table.states[self.state].symbol
    }

    #[inline(always)]
    pub(crate) fn update(&mut self, bits: &mut impl Bits) {
        let e = self.table.states[self.state];
        self.state = usize::from(e.base) + bits.read(u32::from(e.bits)) as usize;
    }
}

/// Predefined distributions of literal lengths, match lengths and offsets (accuracies 6, 6, 5).
pub(crate) const LL_DEFAULT: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, -1,
    -1, -1, -1,
];
pub(crate) const ML_DEFAULT: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
pub(crate) const OF_DEFAULT: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];
