//! Table-based ANS (tANS, as in Yann Collet's FSE) over static distributions.
//!
//! All tables share one state space of `1 << LOG` states, so a single state can code
//! symbols from different tables in any agreed order, and raw bits can sit between them in
//! the same bitstream. The encoder runs backwards over the symbols and writes bits forwards;
//! the decoder reads the bits backwards, from a marker bit at the end, so it sees symbols
//! in their original order. The final state costs only `LOG` bits.

use crate::Error;

pub(crate) const LOG: u32 = 12;
const SIZE: usize = 1 << LOG;

/// One static distribution, ready for coding.
#[derive(Debug)]
pub(crate) struct Table {
    /// Per state: symbol (bits 0..16), bits to read (16..20), next state base (20..32).
    decode: Vec<u32>,
    /// Per symbol: `(delta_bits, delta_state)` as in FSE; frequency 0 symbols cannot be coded.
    encode: Vec<(u32, i32)>,
    freq: Vec<u16>,
    /// Encoder state transitions, indexed by `(state >> bits) + delta_state`.
    next: Vec<u16>,
}

impl Table {
    /// Builds a table from frequencies that sum to `1 << LOG`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    pub(crate) fn new(freq: &[u16]) -> Self {
        debug_assert_eq!(freq.iter().map(|&f| usize::from(f)).sum::<usize>(), SIZE);
        let mut spread = vec![0u16; SIZE];
        let step = (SIZE >> 1) + (SIZE >> 3) + 3;
        let mut pos = 0;
        for (s, &f) in freq.iter().enumerate() {
            for _ in 0..f {
                spread[pos] = s as u16;
                pos = (pos + step) & (SIZE - 1);
            }
        }
        let mut next_state: Vec<u32> = freq.iter().map(|&f| u32::from(f)).collect();
        let mut decode = vec![0u32; SIZE];
        for (u, slot) in decode.iter_mut().enumerate() {
            let s = usize::from(spread[u]);
            let x = next_state[s];
            next_state[s] += 1;
            let bits = LOG - x.ilog2();
            let base = (x << bits) - SIZE as u32;
            *slot = s as u32 | (bits << 16) | (base << 20);
        }
        let mut cumul = vec![0u32; freq.len() + 1];
        for (s, &f) in freq.iter().enumerate() {
            cumul[s + 1] = cumul[s] + u32::from(f);
        }
        let mut fill = cumul.clone();
        let mut next = vec![0u16; SIZE];
        for (u, &s) in spread.iter().enumerate() {
            let s = usize::from(s);
            next[fill[s] as usize] = (SIZE + u) as u16;
            fill[s] += 1;
        }
        let encode = freq
            .iter()
            .enumerate()
            .map(|(s, &f)| match f {
                0 => (0, 0),
                1 => ((LOG << 16) - SIZE as u32, cumul[s] as i32 - 1),
                _ => {
                    let max_bits = LOG - (u32::from(f) - 1).ilog2();
                    let min_state_plus = u32::from(f) << max_bits;
                    (
                        (max_bits << 16).wrapping_sub(min_state_plus),
                        cumul[s] as i32 - i32::from(f),
                    )
                }
            })
            .collect();
        Self {
            decode,
            encode,
            freq: freq.to_vec(),
            next,
        }
    }

    pub(crate) fn freq(&self, symbol: usize) -> u16 {
        self.freq[symbol]
    }

    /// The decoding table, for [`Reader::symbol_in`].
    pub(crate) fn states(&self) -> &[u32] {
        &self.decode
    }
}

/// Bits appended least significant first; finished with a marker bit.
#[derive(Debug, Default)]
pub(crate) struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    count: u32,
}

impl BitWriter {
    #[inline]
    pub(crate) fn put(&mut self, value: u64, count: u32) {
        debug_assert!(count <= 32);
        self.acc |= (value & ((1u64 << count) - 1)) << self.count;
        self.count += count;
        while self.count >= 8 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.count -= 8;
        }
    }

    /// Up to 64 bits, as two halves the reader takes high half first.
    pub(crate) fn put_long(&mut self, value: u64, count: u32) {
        if count <= 32 {
            self.put(value, count);
        } else {
            self.put(value, 32);
            self.put(value >> 32, count - 32);
        }
    }

    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.put(1, 1);
        if self.count > 0 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.push(self.acc as u8);
        }
        out.extend_from_slice(&self.out);
    }
}

/// Codes `symbols` (each with its table) and the raw `extras` between them. `events` lists,
/// in decoding order, either a symbol index into `symbols` or raw bits.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Event<'t> {
    Symbol(&'t Table, u16),
    Bits(u64, u32),
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn encode(events: &[Event<'_>], out: &mut Vec<u8>) {
    let mut w = BitWriter::default();
    let mut state = SIZE as u32;
    for event in events.iter().rev() {
        match *event {
            Event::Bits(value, count) => w.put_long(value, count),
            Event::Symbol(table, symbol) => {
                let (delta_bits, delta_state) = table.encode[usize::from(symbol)];
                let bits = state.wrapping_add(delta_bits) >> 16;
                w.put(u64::from(state), bits);
                let index = (i64::from(state >> bits) + i64::from(delta_state)) as usize;
                state = u32::from(table.next[index]);
            }
        }
    }
    w.put(u64::from(state) - SIZE as u64, LOG);
    w.finish(out);
}

/// Reads the bitstream backwards from its marker bit.
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    /// Bits not yet read: they are `data`'s bits `0..remaining`.
    remaining: usize,
    /// 64 bits of `data` starting at bit `window_start`.
    window: u64,
    window_start: usize,
    state: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        let last = *data.last().ok_or(Error::Truncated)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        let remaining = (data.len() - 1) * 8 + last.ilog2() as usize;
        let mut r = Self {
            data,
            remaining,
            window: 0,
            window_start: usize::MAX,
            state: 0,
        };
        r.state = usize::try_from(r.bits(LOG)?).map_err(|_| Error::Corrupt)?;
        Ok(r)
    }

    /// Loads the 8 bytes ending at the byte holding the next unread bit.
    #[cold]
    fn refill(&mut self) {
        let end = self.remaining.div_ceil(8).min(self.data.len());
        let start = end.saturating_sub(8);
        let mut word = [0u8; 8];
        word[..end - start].copy_from_slice(&self.data[start..end]);
        self.window = u64::from_le_bytes(word);
        self.window_start = start * 8;
    }

    /// The next `count` (at most 32) bits.
    #[inline]
    pub(crate) fn bits(&mut self, count: u32) -> Result<u64, Error> {
        let count_usize = count as usize;
        if count_usize > self.remaining {
            return Err(Error::Truncated);
        }
        let low = self.remaining - count_usize;
        if low < self.window_start || self.window_start == usize::MAX {
            self.refill();
        }
        self.remaining = low;
        let value = self.window >> (low - self.window_start);
        Ok(value & ((1u64 << count) - 1))
    }

    pub(crate) fn bits_long(&mut self, count: u32) -> Result<u64, Error> {
        if count <= 32 {
            return self.bits(count);
        }
        let high = self.bits(count - 32)?;
        let low = self.bits(32)?;
        Ok((high << 32) | low)
    }

    #[inline]
    pub(crate) fn symbol(&mut self, table: &Table) -> Result<usize, Error> {
        self.symbol_in(&table.decode)
    }

    /// [`Reader::symbol`] with the table's decoding states at hand: one load fewer between
    /// a symbol and the next when the next table depends on it.
    #[inline]
    pub(crate) fn symbol_in(&mut self, states: &[u32]) -> Result<usize, Error> {
        let entry = *states.get(self.state).ok_or(Error::Corrupt)?;
        let symbol = (entry & 0xffff) as usize;
        let bits = (entry >> 16) & 0xf;
        let base = (entry >> 20) as usize;
        self.state = base + usize::try_from(self.bits(bits)?).map_err(|_| Error::Corrupt)?;
        Ok(symbol)
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::many_single_char_names
)]
mod tests {
    use super::*;

    fn normalized(counts: &[u32]) -> Vec<u16> {
        let total: u32 = counts.iter().sum();
        let mut freq: Vec<u16> = counts
            .iter()
            .map(|&c| {
                if c == 0 {
                    0
                } else {
                    ((c as usize * SIZE) / total as usize).max(1) as u16
                }
            })
            .collect();
        let sum: i32 = freq.iter().map(|&f| i32::from(f)).sum();
        let big = (0..freq.len()).max_by_key(|&i| freq[i]).unwrap_or(0);
        freq[big] = (i32::from(freq[big]) + SIZE as i32 - sum) as u16;
        freq
    }

    #[test]
    fn roundtrip_mixed_tables_and_bits() {
        let a = Table::new(&normalized(&[50, 30, 10, 5, 3, 1, 1]));
        let b = Table::new(&normalized(&[1, 1, 1, 4000, 2, 0, 90]));
        let mut rng = 0x1234_5678_u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut events = Vec::new();
        for _ in 0..50_000 {
            let r = next();
            match r % 3 {
                0 => events.push(Event::Symbol(&a, (r >> 8) as u16 % 7)),
                1 => {
                    let s = [0u16, 1, 2, 3, 4, 6][(r >> 8) as usize % 6];
                    events.push(Event::Symbol(&b, s));
                }
                _ => {
                    let count = ((r >> 8) % 63) as u32;
                    events.push(Event::Bits(next() & ((1u64 << count) - 1), count));
                }
            }
        }
        let mut out = Vec::new();
        encode(&events, &mut out);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        for e in &events {
            match *e {
                Event::Symbol(t, s) => assert_eq!(r.symbol(t).ok(), Some(usize::from(s))),
                Event::Bits(v, c) => assert_eq!(r.bits_long(c).ok(), Some(v)),
            }
        }
        assert_eq!(r.remaining, 0);
    }

    #[test]
    fn single_symbol_tables_and_tiny_streams() {
        let only = Table::new(&normalized(&[0, 7]));
        let events = vec![Event::Symbol(&only, 1); 5];
        let mut out = Vec::new();
        encode(&events, &mut out);
        assert!(out.len() <= 3);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        for _ in 0..5 {
            assert_eq!(r.symbol(&only).ok(), Some(1));
        }
    }

    #[test]
    fn garbage_does_not_panic() {
        let t = Table::new(&normalized(&[5, 9, 1, 0, 3]));
        let mut rng = 99u64;
        for len in 0..200 {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    (rng >> 56) as u8
                })
                .collect();
            if let Ok(mut r) = Reader::new(&data) {
                for _ in 0..300 {
                    if r.symbol(&t).is_err() || r.bits_long(40).is_err() {
                        break;
                    }
                }
            }
        }
    }
}
