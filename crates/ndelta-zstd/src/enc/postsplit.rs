//! libzstd 1.5.7's block splitter after parsing (strategies btopt and up): a block's sequences
//! are cut in halves, recursively, wherever the estimated sizes of the halves beat the whole;
//! partitions then go out as blocks of their own, with repeat offsets reconciled.

use alloc::vec::Vec;

use super::block::{self, Entropy, KINDS, Seq, Strategy, codes, ll_bits, ml_bits};
use super::fse;
use super::huf::{self, Repeat};
use super::histogram;
use super::opt::update_rep;

/// Fewer sequences than this are not split further.
const MIN_SEQUENCES: usize = 300;
/// The most splits in a block.
const MAX_SPLITS: usize = 196;
/// Literals this short (or shorter) are estimated raw.
const LITERALS_MIN: usize = 63;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LitType {
    Basic,
    Rle,
    Compressed,
    Repeat,
}

/// The literals' mode for an estimate (libzstd's `ZSTD_buildBlockEntropyStats_literals`):
/// the mode, the description size, and the table to estimate with.
fn literal_stats(src: &[u8], prev: &Entropy, strategy: Strategy, disabled: bool) -> Result<(LitType, usize, Option<huf::Table>), ()> {
    if disabled {
        return Ok((LitType::Basic, 0, None));
    }
    let least = if prev.huf_repeat == Repeat::Valid { 6 } else { LITERALS_MIN };
    if src.len() <= least {
        return Ok((LitType::Basic, 0, None));
    }
    let mut count = [0u32; 256];
    let mut max = 255;
    let largest = histogram(&mut count, &mut max, src) as usize;
    if largest == src.len() {
        return Ok((LitType::Rle, 0, None));
    }
    if largest <= (src.len() >> 7) + 4 {
        return Ok((LitType::Basic, 0, None));
    }
    let mut repeat = prev.huf_repeat;
    if repeat == Repeat::Check && !prev.huf.as_ref().is_some_and(|t| t.valid_for(&count, max)) {
        repeat = Repeat::None;
    }
    let log = huf::optimal_log(huf::MAX_LOG, src.len(), max, &count, strategy >= Strategy::BtUltra);
    let table = huf::Table::build(&count, max, log);
    let new_size = table.estimate(&count, max);
    let mut scratch = Vec::new();
    // A description that cannot be written is libzstd's error code, a huge size.
    let h_size = table.write(&mut scratch).unwrap_or(usize::MAX);
    if repeat != Repeat::None {
        let old = prev.huf.as_ref().map_or(0, |t| t.estimate(&count, max));
        if old < src.len() && (old <= h_size.wrapping_add(new_size) || h_size.wrapping_add(12) >= src.len()) {
            return Ok((LitType::Repeat, 0, prev.huf.clone()));
        }
    }
    if new_size.wrapping_add(h_size) >= src.len() {
        return Ok((LitType::Basic, 0, None));
    }
    if h_size == usize::MAX {
        return Err(());
    }
    Ok((LitType::Compressed, h_size, Some(table)))
}

/// The estimated size of a block of `literals` and `seqs` (header included), or `None` where
/// libzstd's estimate fails.
fn estimate(literals: &[u8], seqs: &[Seq], prev: &Entropy, strategy: Strategy) -> Option<usize> {
    let (lit_type, h_size, table) = literal_stats(literals, prev, strategy, false).ok()?;
    let lit_size = match lit_type {
        LitType::Basic => literals.len(),
        LitType::Rle => 1,
        LitType::Compressed | LitType::Repeat => {
            let mut count = [0u32; 256];
            let mut max = 255;
            histogram(&mut count, &mut max, literals);
            let t = table.as_ref()?;
            let mut size = t.estimate(&count, max);
            if lit_type == LitType::Compressed {
                size += h_size;
            }
            if literals.len() >= 256 {
                size += 6;
            }
            let n = literals.len();
            size + 3 + usize::from(n >= 1024) + usize::from(n >= 16 << 10)
        }
    };
    let n = seqs.len();
    let mut next = prev.clone();
    let table_codes: Vec<[u32; 3]> = seqs.iter().map(codes).collect();
    let (modes, tables_size) = if n == 0 {
        ([0u8; 3], 0)
    } else {
        let mut out = Vec::new();
        let (modes, _) = block::sequence_tables(&mut out, &table_codes, &prev.clone(), &mut next, strategy).ok()?;
        (modes, out.len())
    };
    let mut seq_size = 1 + 1 + usize::from(n >= 128) + usize::from(n >= 0x7F00);
    // Offsets, literal lengths, match lengths, as libzstd adds them up.
    for k in [1usize, 0, 2] {
        let symbols: Vec<u8> = table_codes.iter().map(|c| c[k] as u8).collect();
        let mut count = [0u32; 64];
        let mut max = KINDS[k].max;
        histogram(&mut count, &mut max, &symbols);
        let bits = match modes[k] {
            0 => Some(fse::cross_entropy_cost(KINDS[k].default, KINDS[k].default_log, &count, max)),
            1 => Some(0),
            _ => next.fse[k].as_ref().and_then(|t| fse::table_cost(t, &count, max)),
        };
        seq_size += match bits {
            None => n * 10,
            Some(mut bits) => {
                for c in &table_codes {
                    bits += match k {
                        0 => ll_bits(c[0]),
                        1 => c[1],
                        _ => ml_bits(c[2]),
                    } as usize;
                }
                bits >> 3
            }
        };
    }
    Some(seq_size + tables_size + lit_size + 3)
}

/// The literals of `seqs[start..end]` within the block's `literals` (to its end for the last).
fn literals_of<'a>(seqs: &[Seq], literals: &'a [u8], start: usize, end: usize) -> &'a [u8] {
    let before: usize = seqs[..start].iter().map(|s| s.lit_len as usize).sum();
    if end == seqs.len() {
        return &literals[before..];
    }
    let within: usize = seqs[start..end].iter().map(|s| s.lit_len as usize).sum();
    &literals[before..before + within]
}

#[allow(clippy::disallowed_methods)] // one a split of a block (128 KiB at most)
fn split_helper(splits: &mut Vec<usize>, start: usize, end: usize, seqs: &[Seq], literals: &[u8], prev: &Entropy, strategy: Strategy) {
    if end - start < MIN_SEQUENCES || splits.len() >= MAX_SPLITS {
        return;
    }
    let mid = start.midpoint(end);
    let whole = estimate(literals_of(seqs, literals, start, end), &seqs[start..end], prev, strategy);
    let first = estimate(literals_of(seqs, literals, start, mid), &seqs[start..mid], prev, strategy);
    let second = estimate(literals_of(seqs, literals, mid, end), &seqs[mid..end], prev, strategy);
    let (Some(whole), Some(first), Some(second)) = (whole, first, second) else { return };
    if first + second < whole {
        split_helper(splits, start, mid, seqs, literals, prev, strategy);
        splits.push(mid);
        split_helper(splits, mid, end, seqs, literals, prev, strategy);
    }
}

/// Where to cut the block's sequences (libzstd's `ZSTD_deriveBlockSplits`): the sequence
/// indices that start each partition after the first.
pub(crate) fn splits(seqs: &[Seq], literals: &[u8], prev: &Entropy, strategy: Strategy) -> Vec<usize> {
    let mut out = Vec::new();
    if seqs.len() > 4 {
        split_helper(&mut out, 0, seqs.len(), seqs, literals, prev, strategy);
    }
    out
}

fn resolve(rep: &[u32; 3], off_base: u32, ll0: bool) -> u32 {
    match off_base - 1 + u32::from(ll0) {
        0 => rep[0],
        1 => rep[1],
        2 => rep[2],
        _ => rep[0].wrapping_sub(1),
    }
}

/// Rewrites repeat offsets that the decoder would resolve differently (after raw or RLE
/// partitions) as plain offsets (libzstd's `ZSTD_seqStore_resolveOffCodes`).
pub(crate) fn resolve_offsets(d_rep: &mut [u32; 3], c_rep: &mut [u32; 3], seqs: &mut [Seq]) {
    for s in seqs {
        let ll0 = s.lit_len == 0;
        let original = s.off_base;
        if original <= 3 {
            let d = resolve(d_rep, original, ll0);
            let c = resolve(c_rep, original, ll0);
            if d != c {
                s.off_base = c.wrapping_add(3);
            }
        }
        update_rep(d_rep, s.off_base, ll0);
        update_rep(c_rep, original, ll0);
    }
}

/// The literal bytes of `seqs` plus their match bytes.
pub(crate) fn covered(seqs: &[Seq]) -> usize {
    seqs.iter().map(|s| (s.lit_len + s.match_len) as usize).sum()
}

/// Splits of `seqs` as (sequence range, literal range).
#[allow(clippy::disallowed_methods)] // one a partition of a block (128 KiB at most)
pub(crate) fn partitions(seqs: &[Seq], literals: &[u8], cuts: &[usize]) -> Vec<(usize, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for &end in cuts.iter().chain(core::iter::once(&seqs.len())) {
        let lits = literals_of(seqs, literals, start, end);
        let lit_start = lits.as_ptr() as usize - literals.as_ptr() as usize;
        out.push((start, end, lit_start, lit_start + lits.len()));
        start = end;
    }
    out
}
