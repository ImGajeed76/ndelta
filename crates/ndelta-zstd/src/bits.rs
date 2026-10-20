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
}

impl<'a> Backward<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        let last = *data.last().ok_or(Error::Corrupt)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        Ok(Self { data, left: data.len() * 8 - last.leading_zeros() as usize - 1, over: 0 })
    }

    /// The `n` bits (at most 56) below bit `top`, zeros below the start.
    #[inline]
    fn window(&self, top: usize, n: u32) -> u64 {
        let n = n as usize;
        if top >= n {
            let lo = top - n;
            let byte = lo / 8;
            let mut w = [0u8; 8];
            let end = (byte + 8).min(self.data.len());
            w[..end - byte].copy_from_slice(&self.data[byte..end]);
            (u64::from_le_bytes(w) >> (lo % 8)) & ((1u64 << n) - 1)
        } else {
            self.window(top, top as u32) << (n - top)
        }
    }

    /// Reads `n` bits (at most 56).
    #[inline]
    pub(crate) fn read(&mut self, n: u32) -> u64 {
        if n == 0 {
            return 0;
        }
        let v = self.window(self.left, n);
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
    #[inline]
    pub(crate) fn peek(&self, n: u32) -> u64 {
        if n == 0 { 0 } else { self.window(self.left, n) }
    }

    /// Marks `n` bits as read.
    #[inline]
    pub(crate) fn skip(&mut self, n: u32) {
        let _ = self.read(n);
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
