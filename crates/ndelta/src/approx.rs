//! Approximate copies: base bytes plus sparse byte differences, as in bsdiff, for recompiled
//! code where many addresses move by the same amount.
//!
//! Each base copy first says whether it is exact. Otherwise every byte carries a flag,
//! "changed", whose context is the base byte before it, whether the previous byte changed,
//! and whether the distance since the last change repeats one of the previous two gaps
//! (fields at a fixed stride in tables and in instruction sequences). A changed byte then
//! codes its difference from the base byte, in the context of the previous difference while
//! a multi-byte field is changing, else of the base byte before it. Both use finely
//! adapting probabilities ([`FineProb`]), since most flags are near-certain.

use crate::Error;
use crate::rc::{Decoder, Encoder, FineProb, Prob};

const PERIODS: usize = 4;

#[derive(Debug)]
pub(crate) struct Approx {
    exact: [Prob; 2],
    changed: Vec<FineProb>,
    diff: Vec<[FineProb; 256]>,
    last_exact: bool,
    /// Output positions of the last three changed bytes, newest first.
    changes: [usize; 3],
    prev_changed: bool,
    prev_diff: u8,
}

impl Approx {
    pub(crate) fn new() -> Self {
        Self {
            exact: [0; 2],
            changed: vec![0; 256 * 2 * PERIODS],
            diff: vec![[0; 256]; 512],
            last_exact: false,
            changes: [0; 3],
            prev_changed: false,
            prev_diff: 0,
        }
    }

    #[inline]
    fn context(&self, base: &[u8], q: usize, p: usize) -> usize {
        let before = if q > 0 { base[q - 1] } else { 0 };
        let gap = p - self.changes[0];
        let period = usize::from(gap == self.changes[0] - self.changes[1]) * 2
            + usize::from(gap == self.changes[1] - self.changes[2]);
        (usize::from(before) * 2 + usize::from(self.prev_changed)) * PERIODS + period
    }

    /// The previous difference while a multi-byte field is changing, else the base byte
    /// before.
    #[inline]
    fn diff_context(&self, base: &[u8], q: usize) -> usize {
        if self.prev_changed {
            usize::from(self.prev_diff)
        } else {
            256 + if q > 0 { usize::from(base[q - 1]) } else { 0 }
        }
    }

    #[inline]
    fn record(&mut self, p: usize, diff: u8) {
        self.prev_changed = diff != 0;
        if diff != 0 {
            self.changes = [p, self.changes[0], self.changes[1]];
            self.prev_diff = diff;
        }
    }

    /// Codes the copy of `base[src..]` that produced `new` at output position `at`.
    pub(crate) fn encode(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        src: usize,
        new: &[u8],
        at: usize,
    ) {
        let source = &base[src..src + new.len()];
        let exact = source == new;
        enc.bit(&mut self.exact[usize::from(self.last_exact)], exact);
        self.last_exact = exact;
        if exact {
            return;
        }
        for (k, (&b, &s)) in new.iter().zip(source).enumerate() {
            let diff = b.wrapping_sub(s);
            let c = self.context(base, src + k, at + k);
            enc.fine_bit(&mut self.changed[c], diff != 0);
            if diff != 0 {
                let dc = self.diff_context(base, src + k);
                let tree = &mut self.diff[dc];
                let mut node = 1;
                for i in (0..8).rev() {
                    let bit = (diff >> i) & 1;
                    enc.fine_bit(&mut tree[node], bit != 0);
                    node = (node << 1) | usize::from(bit);
                }
            }
            self.record(at + k, diff);
        }
    }

    /// Applies the differences to `out[at..]`, which holds the copied `base[src..]`.
    pub(crate) fn decode(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        src: usize,
        out: &mut [u8],
        at: usize,
    ) -> Result<(), Error> {
        let exact = dec.bit(&mut self.exact[usize::from(self.last_exact)]);
        self.last_exact = exact;
        if exact {
            return Ok(());
        }
        for (k, byte) in out[at..].iter_mut().enumerate() {
            let c = self.context(base, src + k, at + k);
            let mut diff = 0;
            if dec.fine_bit(&mut self.changed[c]) {
                let dc = self.diff_context(base, src + k);
                let tree = &mut self.diff[dc];
                let mut node = 1;
                for _ in 0..8 {
                    node = (node << 1) | usize::from(dec.fine_bit(&mut tree[node]));
                }
                #[allow(clippy::cast_possible_truncation)]
                {
                    diff = node as u8;
                }
                if diff == 0 {
                    return Err(Error::Corrupt);
                }
                *byte = byte.wrapping_add(diff);
            }
            self.record(at + k, diff);
        }
        Ok(())
    }
}
