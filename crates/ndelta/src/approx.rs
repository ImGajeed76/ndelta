//! Approximate copies: base bytes plus sparse byte differences, as in bsdiff, for recompiled
//! code where many addresses move by the same amount.
//!
//! Each base copy first says whether it is exact. Otherwise every byte carries a flag,
//! "changed", whose context is the base byte before it (in the look-ahead variant, the high
//! halves of the base bytes before and after), whether the previous byte changed, and
//! whether the distance since the last change repeats one of the previous two gaps (fields
//! at a fixed stride in tables and instruction streams). A changed byte then codes its
//! difference from the base byte: inside a field in the context of the previous difference
//! and its carry, so a pointer moved by a constant costs almost nothing past its first byte;
//! at the start of a field in the context of the last field's first difference. All of it
//! uses finely adapting probabilities ([`FineProb`]), since most flags are near-certain.

use crate::Error;
use crate::rc::{Decoder, Encoder, FineProb, Prob};

const PERIODS: usize = 4;
const FLAG_CONTEXTS: usize = 256 * 2 * PERIODS;
/// Difference contexts: previous difference and carry inside a field, then the start of a
/// field.
const DIFF_CONTEXTS: usize = 512 + 256;

#[derive(Debug)]
pub(crate) struct Approx {
    /// Whether flags look at the base byte after as well as the one before.
    ahead: bool,
    exact: [Prob; 2],
    changed: Vec<FineProb>,
    diff: Vec<[FineProb; 256]>,
    last_exact: bool,
    /// Output positions of the last three changed bytes, newest first.
    changes: [usize; 3],
    prev_changed: bool,
    prev_diff: u8,
    /// Difference of the first changed byte of the last changed field.
    lead_diff: u8,
}

impl Approx {
    pub(crate) fn new(ahead: bool) -> Self {
        Self {
            ahead,
            exact: [0; 2],
            changed: vec![0; FLAG_CONTEXTS],
            diff: vec![[0; 256]; DIFF_CONTEXTS],
            last_exact: false,
            changes: [0; 3],
            prev_changed: false,
            prev_diff: 0,
            lead_diff: 0,
        }
    }

    #[inline]
    fn context(&self, base: &[u8], q: usize, p: usize) -> usize {
        let before = if q > 0 { base[q - 1] } else { 0 };
        let around = if self.ahead {
            (before & 0xf0) | (base.get(q + 1).copied().unwrap_or(0) >> 4)
        } else {
            before
        };
        let gap = p - self.changes[0];
        let period = usize::from(gap == self.changes[0] - self.changes[1]) * 2
            + usize::from(gap == self.changes[1] - self.changes[2]);
        (usize::from(around) * 2 + usize::from(self.prev_changed)) * PERIODS + period
    }

    /// Inside a changing field, the previous difference and whether adding it carried into
    /// this byte (addresses moved by a constant); at the start of a field, the last field's
    /// first difference and the base byte before.
    #[inline]
    fn diff_context(&self, base: &[u8], q: usize) -> usize {
        let before = if q > 0 { base[q - 1] } else { 0 };
        if self.prev_changed {
            let carry = u16::from(before) + u16::from(self.prev_diff) > 255;
            usize::from(self.prev_diff) * 2 + usize::from(carry)
        } else {
            512 + usize::from((self.lead_diff & 0xf0) | (before >> 4))
        }
    }

    #[inline]
    fn record(&mut self, p: usize, diff: u8) {
        if diff != 0 {
            if self.changes[0] + 1 != p {
                self.lead_diff = diff;
            }
            self.changes = [p, self.changes[0], self.changes[1]];
            self.prev_diff = diff;
        }
        self.prev_changed = diff != 0;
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
            #[cfg(feature = "research")]
            stats::add(
                usize::from(diff != 0),
                crate::rc::fine_cost(self.changed[c], diff != 0),
            );
            enc.fine_bit(&mut self.changed[c], diff != 0);
            if diff != 0 {
                let dc = self.diff_context(base, src + k);
                let tree = &mut self.diff[dc];
                let mut node = 1;
                for i in (0..8).rev() {
                    let bit = (diff >> i) & 1;
                    #[cfg(feature = "research")]
                    stats::add(2, crate::rc::fine_cost(tree[node], bit != 0));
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

/// Bits spent on unchanged flags, changed flags and differences, for research.
#[cfg(feature = "research")]
#[doc(hidden)]
pub mod stats {
    use std::cell::RefCell;

    thread_local! {
        static BITS: RefCell<[f64; 3]> = const { RefCell::new([0.0; 3]) };
        static COUNTS: RefCell<[u64; 3]> = const { RefCell::new([0; 3]) };
    }

    pub(crate) fn add(kind: usize, bits: f64) {
        BITS.with(|b| b.borrow_mut()[kind] += bits);
        COUNTS.with(|c| c.borrow_mut()[kind] += 1);
    }

    /// Bytes and events per kind since the last call: unchanged flags, changed flags,
    /// difference bits.
    #[must_use]
    pub fn take() -> [(f64, u64); 3] {
        let bits = BITS.with(|b| std::mem::take(&mut *b.borrow_mut()));
        let counts = COUNTS.with(|c| std::mem::take(&mut *c.borrow_mut()));
        std::array::from_fn(|k| (bits[k] / 8.0, counts[k]))
    }
}
