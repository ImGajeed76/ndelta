//! Compression that reproduces libzstd 1.5.7's frames byte for byte: what ndelta needs to
//! rebuild a `.zst` file from its content.

// The arithmetic follows libzstd's mixed signed and unsigned integers, whose wrapping and
// truncation the frames depend on.
#![allow(clippy::cast_sign_loss, clippy::cast_possible_wrap, clippy::needless_range_loop)]
// Reached from the public interface once frames are written whole (next step).
#![allow(dead_code)]

pub(crate) mod block;
pub(crate) mod fse;
pub(crate) mod huf;

use alloc::vec::Vec;

/// A bit writer, least significant bit first, as zstd's streams are written.
pub(crate) struct Bits {
    acc: u64,
    n: u32,
    bytes: Vec<u8>,
}

impl Bits {
    pub(crate) fn new() -> Self {
        Self { acc: 0, n: 0, bytes: Vec::new() }
    }

    /// Adds the low `n` bits of `value` (at most 32 at a time beyond what is pending).
    #[inline]
    pub(crate) fn add(&mut self, value: u64, n: u32) {
        if n == 0 {
            return;
        }
        let value = if n >= 64 { value } else { value & ((1u64 << n) - 1) };
        if self.n + n > 64 {
            self.flush_bytes();
        }
        self.acc |= value << self.n;
        self.n += n;
        if self.n >= 56 {
            self.flush_bytes();
        }
    }

    #[inline]
    fn flush_bytes(&mut self) {
        while self.n >= 8 {
            self.bytes.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Ends a backward-read stream: a one bit marks where it starts.
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.add(1, 1);
        self.finish_plain(out);
    }

    /// Writes the bits, the last byte partly.
    pub(crate) fn finish_plain(mut self, out: &mut Vec<u8>) {
        self.flush_bytes();
        if self.n > 0 {
            self.bytes.push(self.acc as u8);
        }
        out.extend_from_slice(&self.bytes);
    }
}

/// Counts the bytes of `src` (symbols up to `max`): returns the largest count and lowers
/// `max` to the largest symbol present (libzstd's `HIST_count`).
pub(crate) fn histogram(count: &mut [u32], max: &mut u32, src: &[u8]) -> u32 {
    count[..=*max as usize].fill(0);
    if src.is_empty() {
        *max = 0;
        return 0;
    }
    for &b in src {
        count[usize::from(b)] += 1;
    }
    while count[*max as usize] == 0 {
        *max -= 1;
    }
    count[..=*max as usize].iter().copied().max().unwrap_or(0)
}

pub(crate) mod frame;
pub(crate) mod opt;
pub(crate) mod postsplit;
pub(crate) mod split;

// The differential tests call libzstd through its C interface.
#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
