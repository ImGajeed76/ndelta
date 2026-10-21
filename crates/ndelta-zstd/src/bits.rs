//! Bit readers: forward (table descriptions) and backward (entropy-coded streams, read from
//! their last byte, whose highest set bit marks where the stream starts).

use crate::Error;

/// Reads bits from the end of a stream towards its start, most significant first.
pub(crate) struct Backward<'a> {
    data: &'a [u8],
    /// Bits not yet read (the stream as a little-endian number below this bit).
    left: usize,
    /// Bits read past the start (as zeros).
    over: usize,
    /// Eight bytes of the stream from byte `cache_at` (zeros past its end).
    cache: u64,
    cache_at: usize,
}

impl<'a> Backward<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        let last = *data.last().ok_or(Error::Corrupt)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        let mut r = Self { data, left: data.len() * 8 - last.leading_zeros() as usize - 1, over: 0, cache: 0, cache_at: usize::MAX };
        r.refill();
        Ok(r)
    }

    /// Loads the eight bytes that hold the next 57 bits or more.
    #[inline(always)]
    fn refill(&mut self) {
        let at = self.left.saturating_sub(57) / 8;
        let mut w = [0u8; 8];
        let end = (at + 8).min(self.data.len());
        if at < end {
            w[..end - at].copy_from_slice(&self.data[at..end]);
        }
        self.cache = u64::from_le_bytes(w);
        self.cache_at = at;
    }

    /// The `n` bits (at most 56) below bit `left`, zeros below the start.
    #[inline(always)]
    fn window(&mut self, n: u32) -> u64 {
        let n = n as usize;
        if self.left >= n {
            let lo = self.left - n;
            if lo < self.cache_at * 8 {
                self.refill();
            }
            (self.cache >> (lo - self.cache_at * 8)) & ((1u64 << n) - 1)
        } else {
            self.window_past_start(n)
        }
    }

    /// [`Backward::window`] when fewer than `n` bits are left: those bits, then zeros.
    #[cold]
    #[inline(never)]
    fn window_past_start(&mut self, n: usize) -> u64 {
        if self.left == 0 {
            return 0;
        }
        if self.cache_at != 0 {
            self.refill();
        }
        (self.cache & ((1u64 << self.left) - 1)) << (n - self.left)
    }

    /// Reads `n` bits (at most 56).
    #[inline(always)]
    pub(crate) fn read(&mut self, n: u32) -> u64 {
        if n == 0 {
            return 0;
        }
        let v = self.window(n);
        let n = n as usize;
        if self.left >= n {
            self.left -= n;
        } else {
            self.over += n - self.left;
            self.left = 0;
        }
        v
    }

    /// The next `n` bits without reading them.
    #[inline(always)]
    pub(crate) fn peek(&mut self, n: u32) -> u64 {
        if n == 0 { 0 } else { self.window(n) }
    }

    /// Marks `n` bits as read.
    #[inline(always)]
    pub(crate) fn skip(&mut self, n: u32) {
        let n = n as usize;
        if self.left >= n {
            self.left -= n;
        } else {
            self.over += n - self.left;
            self.left = 0;
        }
    }

    /// Whether reads went past the start of the stream.
    pub(crate) fn overflowed(&self) -> bool {
        self.over > 0
    }

    /// Whether every bit was read, and no more.
    pub(crate) fn finished(&self) -> bool {
        self.left == 0 && self.over == 0
    }
}

/// Reads bits forward, least significant first.
pub(crate) struct Forward<'a> {
    data: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Forward<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// The next `n` bits (at most 32) without reading them; zeros past the end.
    pub(crate) fn peek(&self, n: u32) -> u32 {
        let byte = self.pos / 8;
        let mut w = [0u8; 8];
        if byte < self.data.len() {
            let end = (byte + 8).min(self.data.len());
            w[..end - byte].copy_from_slice(&self.data[byte..end]);
        }
        ((u64::from_le_bytes(w) >> (self.pos % 8)) & ((1u64 << n) - 1)) as u32
    }

    pub(crate) fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    /// Bytes read, the last one partly.
    pub(crate) fn bytes(&self) -> usize {
        self.pos.div_ceil(8)
    }
}

/// A backward reader for the sequences, as zstd's: 64 bits at a time, refilled where the
/// caller says (at most 57 bits are read between refills, the format's widest sequence parts).
pub(crate) struct Container<'a> {
    data: &'a [u8],
    /// Eight bytes of the stream from byte `pos` (or the whole stream, zero-padded below).
    bits: u64,
    /// Bits of `bits` read, from the top.
    consumed: u32,
    pos: usize,
    /// Bits at the bottom of `bits` before the stream's start (short streams).
    pad: u32,
}

impl<'a> Container<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        let last = *data.last().ok_or(Error::Corrupt)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        let skip = last.leading_zeros() + 1;
        if data.len() >= 8 {
            let pos = data.len() - 8;
            Ok(Self { data, bits: load(data, pos), consumed: skip, pos, pad: 0 })
        } else {
            let mut w = [0u8; 8];
            w[8 - data.len()..].copy_from_slice(data);
            let pad = (8 - data.len() as u32) * 8;
            Ok(Self { data, bits: u64::from_le_bytes(w), consumed: skip, pos: 0, pad })
        }
    }

    /// Reads `n` bits (at most 57 since the last refill).
    #[inline(always)]
    pub(crate) fn read(&mut self, n: u32) -> u64 {
        let v = if n == 0 || self.consumed >= 64 { 0 } else { (self.bits << self.consumed) >> (64 - n) };
        self.consumed += n;
        v
    }

    /// Moves the window down so that at least 57 unread bits are in it, where the stream has
    /// them.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if self.pad != 0 || self.consumed > 64 {
            return;
        }
        let back = (self.consumed / 8) as usize;
        if self.pos >= back {
            if back == 0 {
                return;
            }
            self.pos -= back;
            self.consumed -= back as u32 * 8;
        } else {
            self.consumed -= self.pos as u32 * 8;
            self.pos = 0;
        }
        self.bits = load(self.data, self.pos);
    }

    /// Whether every bit was read, and no more.
    pub(crate) fn finished(&self) -> bool {
        self.pos == 0 && self.consumed == 64 - self.pad
    }
}

#[inline(always)]
fn load(data: &[u8], pos: usize) -> u64 {
    let b = &data[pos..pos + 8];
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
