//! A block's entropy coding as libzstd 1.5.7 writes it: literals section, sequences section
//! (table modes chosen by its heuristics or costs), and the raw / RLE / compressed choice.

use alloc::vec::Vec;

use super::fse::{self, CTable};
use super::huf::{self, Repeat};
use super::{Bits, histogram};
use crate::fse::{LL_DEFAULT, ML_DEFAULT, OF_DEFAULT};

/// libzstd's strategies, in its numbering.
// All of them, though the levels reproduced make only DFast, Lazy and BtOpt to BtUltra2: comparisons
// (`>= BtOpt`) follow libzstd's order, and the tests name the others.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Strategy {
    Fast = 1,
    DFast = 2,
    Greedy = 3,
    Lazy = 4,
    Lazy2 = 5,
    BtLazy2 = 6,
    BtOpt = 7,
    BtUltra = 8,
    BtUltra2 = 9,
}

/// One sequence: literals, then a match (`off_base`: 1–3 a repeat, else offset + 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seq {
    pub(crate) lit_len: u32,
    pub(crate) off_base: u32,
    pub(crate) match_len: u32,
}

const MAX_LL: u32 = 35;
const MAX_ML: u32 = 52;
const MAX_OFF: u32 = 31;
const DEFAULT_MAX_OFF: u32 = 28;
const LL_LOG: u32 = 9;
const ML_LOG: u32 = 9;
const OFF_LOG: u32 = 8;

/// Extra bits of literal length codes 16 to 35, and match length codes 32 to 52.
const LL_EXTRA: [u32; 20] = [1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const ML_EXTRA: [u32; 21] = [1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

pub(crate) fn ll_code(ll: u32) -> u32 {
    const CODES: [u8; 64] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 16, 17, 17, 18, 18, 19, 19, 20, 20, 20,
        20, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23, 23, 23, 23, 24, 24, 24,
        24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
    ];
    if ll > 63 { fse::high_bit(ll) + 19 } else { u32::from(CODES[ll as usize]) }
}

pub(crate) fn ml_code(ml_base: u32) -> u32 {
    if ml_base > 127 {
        return fse::high_bit(ml_base) + 36;
    }
    if ml_base < 32 {
        return ml_base;
    }
    // Codes 32 to 42 cover 32 to 127: two of one, two, four, eight, sixteen and thirty-two.
    match ml_base {
        32..=33 => 32,
        34..=35 => 33,
        36..=37 => 34,
        38..=39 => 35,
        40..=43 => 36,
        44..=47 => 37,
        48..=55 => 38,
        56..=63 => 39,
        64..=79 => 40,
        80..=95 => 41,
        _ => 42,
    }
}

/// The extra bits of the codes with any (20 literal length codes from 16, 21 match length
/// codes from 32; 0 past them), indexed modulo 32 so that no lookup needs a check.
const fn padded(extra: &[u32]) -> [u32; 32] {
    let mut t = [0u32; 32];
    let mut k = 0;
    while k < extra.len() {
        t[k] = extra[k];
        k += 1;
    }
    t
}
const LL_EXTRA_32: [u32; 32] = padded(&LL_EXTRA);
const ML_EXTRA_32: [u32; 32] = padded(&ML_EXTRA);

pub(crate) fn ll_bits(code: u32) -> u32 {
    if code < 16 { 0 } else { LL_EXTRA_32[(code as usize - 16) % 32] }
}

pub(crate) fn ml_bits(code: u32) -> u32 {
    if code < 32 { 0 } else { ML_EXTRA_32[(code as usize - 32) % 32] }
}

/// Whether a sequence table may be repeated (libzstd's `FSE_repeat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FseRepeat {
    None,
    Check,
    Valid,
}

/// The tables a block leaves for the next one.
#[derive(Clone, Debug)]
pub(crate) struct Entropy {
    pub(crate) huf: Option<huf::Table>,
    pub(crate) huf_repeat: Repeat,
    pub(crate) fse: [Option<CTable>; 3],
    pub(crate) fse_repeat: [FseRepeat; 3],
}

/// What a block leaves for the next one: tables and repeat offsets.
#[derive(Clone, Debug)]
pub(crate) struct BlockState {
    pub(crate) entropy: Entropy,
    pub(crate) reps: [u32; 3],
}

impl BlockState {
    pub(crate) fn new() -> Self {
        Self {
            entropy: Entropy {
                huf: None,
                huf_repeat: Repeat::None,
                fse: [None, None, None],
                fse_repeat: [FseRepeat::None; 3],
            },
            reps: [1, 4, 8],
        }
    }
}

/// The least saving worth a compressed block or literals section.
pub(crate) fn min_gain(size: usize, strategy: Strategy) -> usize {
    let log = if strategy >= Strategy::BtUltra { strategy as u32 - 1 } else { 6 };
    (size >> log) + 2
}

#[allow(clippy::disallowed_methods)] // one block's body (128 KiB and headers at most), written into the frame through `put`
pub(crate) fn raw_literals(out: &mut Vec<u8>, src: &[u8]) {
    let n = src.len() as u32;
    match 1 + usize::from(n > 31) + usize::from(n > 4095) {
        1 => out.push((n << 3) as u8),
        2 => out.extend_from_slice(&((1 << 2) + (n << 4)).to_le_bytes()[..2]),
        _ => out.extend_from_slice(&((3 << 2) + (n << 4)).to_le_bytes()[..3]),
    }
    out.extend_from_slice(src);
}

#[allow(clippy::disallowed_methods)] // one block's body (128 KiB and headers at most), written into the frame through `put`
fn rle_literals(out: &mut Vec<u8>, src: &[u8]) {
    let n = src.len() as u32;
    match 1 + usize::from(n > 31) + usize::from(n > 4095) {
        1 => out.push((1 + (n << 3)) as u8),
        2 => out.extend_from_slice(&(1 + (1 << 2) + (n << 4)).to_le_bytes()[..2]),
        _ => out.extend_from_slice(&(1 + (3 << 2) + (n << 4)).to_le_bytes()[..3]),
    }
    out.push(src[0]);
}

/// Writes the literals section (libzstd's `ZSTD_compressLiterals`), updating `next`'s table.
#[allow(clippy::disallowed_methods)] // one block's body (128 KiB and headers at most), written into the frame through `put`
fn compress_literals(
    out: &mut Vec<u8>,
    src: &[u8],
    prev: &Entropy,
    next: &mut Entropy,
    strategy: Strategy,
    disabled: bool,
    suspect: bool,
) {
    let n = src.len();
    let header = 3 + usize::from(n >= 1024) + usize::from(n >= 16 << 10);
    let mut single = n < 256;
    next.huf.clone_from(&prev.huf);
    next.huf_repeat = prev.huf_repeat;
    let least = if prev.huf_repeat == Repeat::Valid { 6 } else { 8usize << (9 - strategy as u32).min(3) };
    if disabled || n < least {
        raw_literals(out, src);
        return;
    }
    let mut repeat = prev.huf_repeat;
    let flags = huf::Flags {
        prefer_repeat: strategy < Strategy::Lazy && n <= 1024,
        optimal_depth: strategy >= Strategy::BtUltra,
        suspect_uncompressible: suspect,
    };
    if repeat == Repeat::Valid && header == 3 {
        single = true;
    }
    let mut table = prev.huf.clone();
    let mut body = Vec::new();
    let coded = huf::compress(src, !single, &mut table, &mut repeat, flags, &mut body);
    let size = coded.unwrap_or(None);
    let Some(size) = size.filter(|&s| s < n - min_gain(n, strategy)) else {
        raw_literals(out, src);
        return;
    };
    if size == 1 && (n >= 8 || src.iter().all(|&b| b == src[0])) {
        rle_literals(out, src);
        return;
    }
    let kind: u32 = if repeat == Repeat::None { 2 } else { 3 };
    if kind == 2 {
        next.huf = table;
        next.huf_repeat = Repeat::Check;
    }
    let (n32, c) = (n as u32, size as u32);
    match header {
        3 => out.extend_from_slice(&(kind + (u32::from(!single) << 2) + (n32 << 4) + (c << 14)).to_le_bytes()[..3]),
        4 => out.extend_from_slice(&(kind + (2 << 2) + (n32 << 4) + (c << 18)).to_le_bytes()),
        _ => {
            out.extend_from_slice(&(kind + (3 << 2) + (n32 << 4) + (c << 22)).to_le_bytes());
            out.push((c >> 10) as u8);
        }
    }
    out.extend_from_slice(&body);
}

/// Which table of each kind: its predefined distribution, accuracy and limits.
pub(crate) struct Kind {
    pub(crate) default: &'static [i16],
    pub(crate) default_log: u32,
    pub(crate) max: u32,
    pub(crate) log: u32,
}

pub(crate) const KINDS: [Kind; 3] = [
    Kind { default: &LL_DEFAULT, default_log: 6, max: MAX_LL, log: LL_LOG },
    Kind { default: &OF_DEFAULT, default_log: 5, max: MAX_OFF, log: OFF_LOG },
    Kind { default: &ML_DEFAULT, default_log: 6, max: MAX_ML, log: ML_LOG },
];

/// Chooses a table mode (0 predefined, 1 RLE, 2 compressed, 3 repeat), as
/// `ZSTD_selectEncodingType` does.
#[allow(clippy::too_many_arguments)]
fn select_mode(
    repeat: &mut FseRepeat,
    count: &[u32],
    max: u32,
    most: usize,
    nb_seq: usize,
    kind: &Kind,
    prev: Option<&CTable>,
    default_allowed: bool,
    strategy: Strategy,
) -> Result<u8, fse::Failed> {
    if most == nb_seq {
        *repeat = FseRepeat::None;
        return Ok(u8::from(!(default_allowed && nb_seq <= 2)));
    }
    if strategy < Strategy::Lazy {
        if default_allowed {
            let mult = 10 - strategy as usize;
            let dynamic_min = ((1usize << kind.default_log) * mult) >> 3;
            if *repeat == FseRepeat::Valid && nb_seq < 1000 {
                return Ok(3);
            }
            if nb_seq < dynamic_min || most < (nb_seq >> (kind.default_log - 1)) {
                *repeat = FseRepeat::None;
                return Ok(0);
            }
        }
    } else {
        let basic = if default_allowed { fse::cross_entropy_cost(kind.default, kind.default_log, count, max) } else { usize::MAX };
        let repeated = if *repeat == FseRepeat::None { None } else { prev.and_then(|t| fse::table_cost(t, count, max)) };
        let repeated = repeated.unwrap_or(usize::MAX);
        let compressed = (fse::counts_cost(count, max, nb_seq, kind.log)? << 3) + fse::entropy_cost(count, max, nb_seq);
        if basic <= repeated && basic <= compressed {
            *repeat = FseRepeat::None;
            return Ok(0);
        }
        if repeated <= compressed {
            return Ok(3);
        }
    }
    *repeat = FseRepeat::Check;
    Ok(2)
}

/// Codes of one sequence: literal length, offset, match length.
pub(crate) fn codes(s: &Seq) -> [u32; 3] {
    [ll_code(s.lit_len), fse::high_bit(s.off_base), ml_code(s.match_len - 3)]
}

/// Chooses each table's mode and writes the RLE symbols and table descriptions (libzstd's
/// `ZSTD_buildSequencesStatistics`); returns the modes and the size of the last description.
#[allow(clippy::disallowed_methods)] // one block's body (128 KiB and headers at most), written into the frame through `put`
pub(crate) fn sequence_tables(
    out: &mut Vec<u8>,
    table_codes: &[[u32; 3]],
    prev: &Entropy,
    next: &mut Entropy,
    strategy: Strategy,
) -> Result<([u8; 3], usize), fse::Failed> {
    let n = table_codes.len();
    let mut modes = [0u8; 3];
    let mut last_count_size = 0;
    for (k, kind) in KINDS.iter().enumerate() {
        let symbols: Vec<u8> = table_codes.iter().map(|c| c[k] as u8).collect();
        let mut count = [0u32; 64];
        let mut max = kind.max;
        let most = histogram(&mut count, &mut max, &symbols) as usize;
        let default_allowed = k != 1 || max <= DEFAULT_MAX_OFF;
        next.fse_repeat[k] = prev.fse_repeat[k];
        let mode = select_mode(&mut next.fse_repeat[k], &count, max, most, n, kind, prev.fse[k].as_ref(), default_allowed, strategy)?;
        modes[k] = mode;
        match mode {
            1 => {
                next.fse[k] = Some(CTable::rle(max as u8));
                out.push(symbols[0]);
            }
            3 => next.fse[k].clone_from(&prev.fse[k]),
            0 => next.fse[k] = Some(CTable::new(kind.default, kind.default_log)),
            _ => {
                let log = fse::optimal_log(kind.log, n, max);
                let mut total = n;
                let last = usize::from(symbols[n - 1]);
                if count[last] > 1 {
                    count[last] -= 1;
                    total -= 1;
                }
                let norm = fse::normalize(&count, total, max, log, total >= 2048)?.ok_or(fse::Failed)?;
                let start = out.len();
                fse::write_counts(out, &norm, log);
                last_count_size = out.len() - start;
                next.fse[k] = Some(CTable::new(&norm, log));
            }
        }
    }
    Ok((modes, last_count_size))
}

/// Writes the sequences section (header, table descriptions, bitstream); returns the size of
/// the last compressed table description (for libzstd's old-decoder workaround).
#[allow(clippy::disallowed_methods)] // one block's body (128 KiB and headers at most), written into the frame through `put`
fn compress_sequences(out: &mut Vec<u8>, seqs: &[Seq], prev: &Entropy, next: &mut Entropy, strategy: Strategy) -> Result<usize, fse::Failed> {
    let n = seqs.len();
    if n < 128 {
        out.push(n as u8);
    } else if n < 0x7F00 {
        out.push(((n >> 8) + 0x80) as u8);
        out.push(n as u8);
    } else {
        out.push(0xFF);
        out.extend_from_slice(&((n - 0x7F00) as u16).to_le_bytes());
    }
    if n == 0 {
        next.fse.clone_from(&prev.fse);
        next.fse_repeat = prev.fse_repeat;
        return Ok(0);
    }
    let table_codes: Vec<[u32; 3]> = seqs.iter().map(codes).collect();
    let head_at = out.len();
    out.push(0);
    let (modes, last_count_size) = sequence_tables(out, &table_codes, prev, next, strategy)?;
    out[head_at] = (modes[0] << 6) + (modes[1] << 4) + (modes[2] << 2);
    let [ll, of, ml] = &next.fse;
    let (Some(ll), Some(of), Some(ml)) = (ll, of, ml) else { return Err(fse::Failed) };
    let start = out.len();
    encode_sequences(out, seqs, &table_codes, ll, of, ml);
    Ok(if last_count_size != 0 && last_count_size + (out.len() - start) < 4 { usize::MAX } else { 0 })
}

fn encode_sequences(out: &mut Vec<u8>, seqs: &[Seq], codes: &[[u32; 3]], ll: &CTable, of: &CTable, ml: &CTable) {
    let mut w = Bits::new();
    let n = seqs.len();
    let extra = |w: &mut Bits, s: &Seq, c: &[u32; 3]| {
        w.add(u64::from(s.lit_len), ll_bits(c[0]));
        w.add(u64::from(s.match_len - 3), ml_bits(c[2]));
        w.add(u64::from(s.off_base), c[1]);
    };
    let (codes, seqs) = (&codes[..n], &seqs[..n]);
    let (Some((last, codes)), Some((last_seq, seqs))) = (codes.split_last(), seqs.split_last()) else {
        return;
    };
    let mut ml_state = ml.first_state(last[2] as u8);
    let mut of_state = of.first_state(last[1] as u8);
    let mut ll_state = ll.first_state(last[0] as u8);
    extra(&mut w, last_seq, last);
    for (c, s) in codes.iter().zip(seqs).rev() {
        of.encode(&mut w, &mut of_state, c[1] as u8);
        ml.encode(&mut w, &mut ml_state, c[2] as u8);
        ll.encode(&mut w, &mut ll_state, c[0] as u8);
        extra(&mut w, s, c);
    }
    ml.flush(&mut w, ml_state);
    of.flush(&mut w, of_state);
    ll.flush(&mut w, ll_state);
    w.finish(out);
}

/// Codes a block's literals and sequences (libzstd's `ZSTD_entropyCompressSeqStore`): the
/// block body, or `None` where the block goes raw. `next` receives the tables.
pub(crate) fn compress_block_body(
    literals: &[u8],
    seqs: &[Seq],
    block_size: usize,
    prev: &Entropy,
    next: &mut Entropy,
    strategy: Strategy,
    literals_disabled: bool,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let suspect = seqs.is_empty() || literals.len() / seqs.len() >= 20;
    compress_literals(&mut out, literals, prev, next, strategy, literals_disabled, suspect);
    let workaround = compress_sequences(&mut out, seqs, prev, next, strategy).ok()?;
    if workaround == usize::MAX {
        return None;
    }
    if out.len() >= block_size - min_gain(block_size, strategy) {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_their_baselines() {
        // Literal length codes 16+ start at 16, 18, 20, 22, 24, 28, 32, 40, 48, 64, ...
        let ll_base = [16u32, 18, 20, 22, 24, 28, 32, 40, 48, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536];
        for (k, &b) in ll_base.iter().enumerate() {
            assert_eq!(ll_code(b), 16 + k as u32);
            assert_eq!(b % (1 << LL_EXTRA[k]), 0);
        }
        let ml_base = [35u32, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027, 2051, 4099, 8195, 16387, 32771, 65539];
        for (k, &b) in ml_base.iter().enumerate() {
            assert_eq!(ml_code(b - 3), 32 + k as u32);
            assert_eq!(ml_code(b - 4), 31 + k as u32);
        }
    }
}
