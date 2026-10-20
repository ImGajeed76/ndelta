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
