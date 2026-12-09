//! Huffman coding of literals as libzstd 1.5.7 does it: the same sort (ties included), tree,
//! depth limit, code assignment, table description and depth search, so that the bytes match.

use alloc::vec::Vec;

use super::fse::{self, high_bit};
use super::{Bits, histogram};

/// Longest code libzstd builds for literals.
pub(crate) const MAX_LOG: u32 = 11;
/// Longest code the table description allows.
const TABLE_LOG_MAX: u32 = 12;
/// The table accuracy for the weights' FSE description.
const WEIGHTS_LOG: u32 = 6;

/// A code table: the length and value of each symbol's code.
#[derive(Clone, Debug)]
pub(crate) struct Table {
    pub(crate) log: u32,
    pub(crate) max_symbol: u32,
    pub(crate) bits: [u8; 256],
    value: [u16; 256],
}

/// Whether the previous block's table may be used (libzstd's `HUF_repeat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repeat {
    None,
    Check,
    Valid,
}

#[derive(Clone, Copy, Default)]
struct Node {
    count: u32,
    parent: u16,
    byte: u8,
    bits: u8,
}

/// Index 0 of the nodes is libzstd's `huffNode0[0]`, the barrier below the symbols.
const BASE: usize = 1;
const START: usize = 256;
/// The nodes: 256 leaves, 255 internal ones and the barrier. Indices are taken modulo their
/// count (a no-op: the tree never reaches past it), so that none needs a bounds check.
const NODES: usize = 512;
type Nodes = [Node; NODES];

fn bucket(count: u32) -> usize {
    // Distinct buckets for counts below 166, then one per power of two (below 190).
    usize::from(if count < 166 { count as u8 } else { high_bit(count) as u8 + 158 })
}

/// Sorts the symbols by decreasing count into `nodes[BASE..]`, as `HUF_sort` does.
fn sort(nodes: &mut Nodes, count: &[u32], max_symbol: u32) {
    const BUCKETS: usize = 192;
    let n = max_symbol as usize + 1;
    // Room for any `bucket(c) + 1`, so that no index needs a check.
    let mut base = [0u16; 257];
    let mut curr = [0u16; 257];
    for &c in &count[..n] {
        base[bucket(c)] += 1;
    }
    for k in (1..BUCKETS).rev() {
        base[k - 1] += base[k];
        curr[k - 1] = base[k - 1];
    }
    for (s, &c) in count[..n].iter().enumerate() {
        let r = bucket(c) + 1;
        let pos = usize::from(curr[r]);
        curr[r] += 1;
        nodes[(BASE + pos) % NODES].count = c;
        nodes[(BASE + pos) % NODES].byte = s as u8;
    }
    for k in 166..BUCKETS - 1 {
        let size = usize::from(curr[k]) - usize::from(base[k]);
        if size > 1 {
            let start = BASE + usize::from(base[k]);
            quick_sort(&mut nodes[start..start + size], 0, size as isize - 1);
        }
    }
}

fn insertion_sort(a: &mut [Node], low: isize, high: isize) {
    if high <= low {
        return;
    }
    let a = &mut a[low as usize..=high as usize];
    for i in 1..a.len() {
        let key = a[i];
        let mut j = i as isize - 1;
        while j >= 0 && a[j as usize].count < key.count {
            a[j as usize + 1] = a[j as usize];
            j -= 1;
        }
        a[(j + 1) as usize] = key;
    }
}

fn partition(a: &mut [Node], low: isize, high: isize) -> isize {
    let pivot = a[high as usize].count;
    let mut i = low - 1;
    for j in low..high {
        if a[j as usize].count > pivot {
            i += 1;
            a.swap(i as usize, j as usize);
        }
    }
    a.swap((i + 1) as usize, high as usize);
    i + 1
}

fn quick_sort(a: &mut [Node], mut low: isize, mut high: isize) {
    if high - low < 8 {
        insertion_sort(a, low, high);
        return;
    }
    while low < high {
        let idx = partition(a, low, high);
        if idx - low < high - idx {
            quick_sort(a, low, idx - 1);
            low = idx + 1;
        } else {
            quick_sort(a, idx + 1, high);
            high = idx - 1;
        }
    }
}

/// Builds the unlimited tree over the sorted symbols; returns the last symbol with a count.
fn build_tree(nodes: &mut Nodes, max_symbol: u32) -> usize {
    let at = |k: isize| (k + BASE as isize) as usize % NODES;
    let mut last = max_symbol as isize;
    while nodes[at(last)].count == 0 {
        last -= 1;
    }
    let mut low_s = last;
    let root = START as isize + low_s - 1;
    let mut low_n = START as isize;
    let mut next = START as isize;
    nodes[at(next)].count = nodes[at(low_s)].count + nodes[at(low_s - 1)].count;
    nodes[at(low_s)].parent = next as u16;
    nodes[at(low_s - 1)].parent = next as u16;
    next += 1;
    low_s -= 2;
    for k in next..=root {
        nodes[at(k)].count = 1 << 30;
    }
    nodes[0].count = 1 << 31;
    while next <= root {
        let n1 = if nodes[at(low_s)].count < nodes[at(low_n)].count {
            low_s -= 1;
            low_s + 1
        } else {
            low_n += 1;
            low_n - 1
        };
        let n2 = if nodes[at(low_s)].count < nodes[at(low_n)].count {
            low_s -= 1;
            low_s + 1
        } else {
            low_n += 1;
            low_n - 1
        };
        nodes[at(next)].count = nodes[at(n1)].count + nodes[at(n2)].count;
        nodes[at(n1)].parent = next as u16;
        nodes[at(n2)].parent = next as u16;
        next += 1;
    }
    nodes[at(root)].bits = 0;
    for k in (START as isize..root).rev() {
        nodes[at(k)].bits = nodes[at(nodes[at(k)].parent as isize)].bits + 1;
    }
    for k in 0..=last {
        nodes[at(k)].bits = nodes[at(nodes[at(k)].parent as isize)].bits + 1;
    }
    last as usize
}

/// No symbol of this rank (libzstd's `noSymbol`).
const NONE: u32 = 0xF0F0_F0F0;

/// Limits the code lengths to `target`, repaying the excess as `HUF_setMaxHeight` does;
/// returns the longest code.
fn set_max_height(nodes: &mut Nodes, last: usize, target: u32) -> u32 {
    let h = |n: usize| (BASE + n) % NODES;
    // Ranks (at most TABLE_LOG_MAX + 1) modulo the table's 16 entries, a no-op.
    let r = |d: u32| d as usize % 16;
    let largest = u32::from(nodes[h(last)].bits);
    if largest <= target {
        return largest;
    }
    let mut total_cost: i32 = 0;
    let base_cost = 1i32 << (largest - target);
    let mut n = last as isize;
    while u32::from(nodes[h(n as usize)].bits) > target {
        total_cost += base_cost - (1i32 << (largest - u32::from(nodes[h(n as usize)].bits)));
        nodes[h(n as usize)].bits = target as u8;
        n -= 1;
    }
    while u32::from(nodes[h(n as usize)].bits) == target {
        n -= 1;
    }
    total_cost >>= largest - target;
    let mut rank_last = [NONE; 16];
    {
        let mut current = target;
        let mut pos = n;
        while pos >= 0 {
            let b = u32::from(nodes[h(pos as usize)].bits);
            if b < current {
                current = b;
                rank_last[r(target - current)] = pos as u32;
            }
            pos -= 1;
        }
    }
    while total_cost > 0 {
        let mut decrease = high_bit(total_cost as u32) + 1;
        while decrease > 1 {
            let high_pos = rank_last[r(decrease)];
            let low_pos = rank_last[r(decrease - 1)];
            if high_pos == NONE {
                decrease -= 1;
                continue;
            }
            if low_pos == NONE {
                break;
            }
            let high_total = nodes[h(high_pos as usize)].count;
            let low_total = 2 * nodes[h(low_pos as usize)].count;
            if high_total <= low_total {
                break;
            }
            decrease -= 1;
        }
        while decrease <= TABLE_LOG_MAX && rank_last[r(decrease)] == NONE {
            decrease += 1;
        }
        let (d, d1) = (r(decrease), r(decrease - 1));
        total_cost -= 1 << (decrease - 1);
        nodes[h(rank_last[d] as usize)].bits += 1;
        if rank_last[d1] == NONE {
            rank_last[d1] = rank_last[d];
        }
        if rank_last[d] == 0 {
            rank_last[d] = NONE;
        } else {
            rank_last[d] -= 1;
            if u32::from(nodes[h(rank_last[d] as usize)].bits) != target - decrease {
                rank_last[d] = NONE;
            }
        }
    }
    while total_cost < 0 {
        if rank_last[1] == NONE {
            while u32::from(nodes[h(n as usize)].bits) == target {
                n -= 1;
            }
            nodes[h((n + 1) as usize)].bits -= 1;
            rank_last[1] = (n + 1) as u32;
            total_cost += 1;
            continue;
        }
        nodes[h(rank_last[1] as usize + 1)].bits -= 1;
        rank_last[1] += 1;
        total_cost += 1;
    }
    target
}

impl Table {
    /// Builds the code of `count` (symbols up to `max_symbol`, at least two present) with
    /// codes of at most `max_bits` (libzstd's `HUF_buildCTable`).
    pub(crate) fn build(count: &[u32], max_symbol: u32, max_bits: u32) -> Self {
        let max_bits = if max_bits == 0 { MAX_LOG } else { max_bits };
        let mut nodes = [Node::default(); NODES];
        sort(&mut nodes, count, max_symbol);
        let last = build_tree(&mut nodes, max_symbol);
        let longest = set_max_height(&mut nodes, last, max_bits);
        // Code lengths (at most TABLE_LOG_MAX) modulo the 16 ranks, a no-op.
        let mut per_rank = [0u16; 16];
        for node in &nodes[BASE..=BASE + last] {
            per_rank[usize::from(node.bits) % 16] += 1;
        }
        let mut start = [0u16; 16];
        let mut min = 0u16;
        for k in (1..=longest as usize % 16).rev() {
            start[k] = min;
            min += per_rank[k];
            min >>= 1;
        }
        let mut bits = [0u8; 256];
        for node in &nodes[BASE..=BASE + max_symbol as u8 as usize] {
            bits[usize::from(node.byte)] = node.bits;
        }
        let mut value = [0u16; 256];
        for (v, &b) in value.iter_mut().zip(&bits).take(max_symbol as usize + 1) {
            let b = usize::from(b) % 16;
            *v = start[b];
            start[b] = start[b].wrapping_add(1);
        }
        Self { log: longest, max_symbol, bits, value }
    }

    /// Writes the table description (libzstd's `HUF_writeCTable`).
    #[allow(clippy::disallowed_methods)] // a Huffman header (129 bytes at most) and one block's literals (128 KiB at most)
    pub(crate) fn write(&self, out: &mut Vec<u8>) -> Result<usize, fse::Failed> {
        let max = self.max_symbol as usize;
        let weights: Vec<u8> =
            self.bits[..max].iter().map(|&b| if b == 0 { 0 } else { (self.log + 1 - u32::from(b)) as u8 }).collect();
        let mut packed = Vec::new();
        let size = compress_weights(&weights, &mut packed)?;
        if size > 1 && size < max / 2 {
            out.push(size as u8);
            out.extend_from_slice(&packed);
            return Ok(size + 1);
        }
        if max > 128 {
            return Err(fse::Failed);
        }
        out.push((128 + (max - 1)) as u8);
        for k in (0..max).step_by(2) {
            let second = weights.get(k + 1).copied().unwrap_or(0);
            out.push((weights[k] << 4) + second);
        }
        Ok(max.div_ceil(2) + 1)
    }

    /// The size in bytes of coding `count` (rounded down).
    pub(crate) fn estimate(&self, count: &[u32], max_symbol: u32) -> usize {
        let bits: usize = self.bits.iter().zip(count).take(max_symbol as usize + 1).map(|(&b, &c)| usize::from(b) * c as usize).sum();
        bits >> 3
    }

    /// Whether every symbol present in `count` has a code.
    pub(crate) fn valid_for(&self, count: &[u32], max_symbol: u32) -> bool {
        self.max_symbol >= max_symbol && self.bits.iter().zip(count).take(max_symbol as usize + 1).all(|(&b, &c)| c == 0 || b != 0)
    }

    /// Codes `src` as one stream.
    fn compress_1x(&self, src: &[u8], out: &mut Vec<u8>) -> usize {
        let mut w = Bits::new();
        for &b in src.iter().rev() {
            let s = usize::from(b);
            w.add(u64::from(self.value[s]), u32::from(self.bits[s]));
        }
        let start = out.len();
        w.finish(out);
        out.len() - start
    }

    /// Codes `src` as four streams after a jump table; `None` where libzstd declines.
    #[allow(clippy::disallowed_methods)] // a Huffman header (129 bytes at most) and one block's literals (128 KiB at most)
    fn compress_4x(&self, src: &[u8], out: &mut Vec<u8>) -> Option<usize> {
        if src.len() < 12 {
            return None;
        }
        let start = out.len();
        let segment = src.len().div_ceil(4);
        out.extend_from_slice(&[0; 6]);
        for k in 0..4 {
            let part = &src[(k * segment).min(src.len())..((k + 1) * segment).min(src.len())];
            let part = if k == 3 { &src[3 * segment..] } else { part };
            let size = self.compress_1x(part, out);
            if size > 65535 {
                return None;
            }
            if k < 3 {
                out[start + 2 * k..start + 2 * k + 2].copy_from_slice(&(size as u16).to_le_bytes());
            }
        }
        Some(out.len() - start)
    }

    /// Codes `src` in one or four streams; `None` where libzstd keeps the literals raw.
    fn compress_streams(&self, src: &[u8], four: bool, header: usize, out: &mut Vec<u8>) -> Option<usize> {
        let size = if four { self.compress_4x(src, out)? } else { self.compress_1x(src, out) };
        if size == 0 || header + size >= src.len() - 1 {
            return None;
        }
        Some(header + size)
    }
}

/// Compresses the weights with FSE: `Ok(0)` when not compressible, `Ok(1)` when all are one
/// value (libzstd's `HUF_compressWeights`).
fn compress_weights(weights: &[u8], out: &mut Vec<u8>) -> Result<usize, fse::Failed> {
    if weights.len() <= 1 {
        return Ok(0);
    }
    let mut count = [0u32; TABLE_LOG_MAX as usize + 1];
    let mut max = TABLE_LOG_MAX;
    let largest = histogram(&mut count, &mut max, weights);
    if largest as usize == weights.len() {
        return Ok(1);
    }
    if largest == 1 {
        return Ok(0);
    }
    let log = fse::optimal_log(WEIGHTS_LOG, weights.len(), max);
    let norm = fse::normalize(&count, weights.len(), max, log, false)?.ok_or(fse::Failed)?;
    let start = out.len();
    fse::write_counts(out, &norm, log);
    let table = fse::CTable::new(&norm, log);
    match fse::compress(weights, &table, out) {
        Some(n) if n > 0 => Ok(out.len() - start),
        _ => {
            out.truncate(start);
            Ok(0)
        }
    }
}

/// The code length to build for `count` (libzstd's `HUF_optimalTableLog`); with `search`,
/// tries each from the least that fits and keeps the smallest estimate.
pub(crate) fn optimal_log(max_log: u32, total: usize, max_symbol: u32, count: &[u32], search: bool) -> u32 {
    if !search {
        return fse::optimal_log_minus(max_log, total, max_symbol, 1);
    }
    let cardinality = count[..=max_symbol as usize].iter().filter(|&&c| c != 0).count() as u32;
    let min_log = high_bit(cardinality) + 1;
    let mut best_size = usize::MAX - 1;
    let mut best_log = max_log;
    for guess in min_log..=max_log {
        let table = Table::build(count, max_symbol, guess);
        if table.log < guess && guess > min_log {
            break;
        }
        let mut scratch = Vec::new();
        let Ok(header) = table.write(&mut scratch) else { continue };
        let size = table.estimate(count, max_symbol) + header;
        if size > best_size.wrapping_add(1) {
            break;
        }
        if size < best_size {
            best_size = size;
            best_log = guess;
        }
    }
    best_log
}

/// The literals' compressed size (description included): `Some(1)` for a single repeated
/// byte, `None` where they stay raw.
pub(crate) type Coded = Option<usize>;

/// Options of [`compress`] (libzstd's `HUF_flags`).
#[derive(Clone, Copy)]
pub(crate) struct Flags {
    pub(crate) prefer_repeat: bool,
    pub(crate) optimal_depth: bool,
    pub(crate) suspect_uncompressible: bool,
}

/// Compresses literals `src` (libzstd's `HUF_compress_internal`) into `out`; `table` holds the
/// previous block's table (if `repeat` allows) and receives the new one.
#[allow(clippy::disallowed_methods)] // a Huffman header (129 bytes at most) and one block's literals (128 KiB at most)
pub(crate) fn compress(
    src: &[u8],
    four: bool,
    table: &mut Option<Table>,
    repeat: &mut Repeat,
    flags: Flags,
    out: &mut Vec<u8>,
) -> Result<Coded, fse::Failed> {
    let start = out.len();
    let reuse = |table: &Option<Table>, out: &mut Vec<u8>| {
        let t = table.as_ref().expect("a repeatable table");
        let size = t.compress_streams(src, four, 0, out);
        if size.is_none() {
            out.truncate(start);
        }
        Ok(size)
    };
    if src.is_empty() {
        return Ok(None);
    }
    if flags.prefer_repeat && *repeat == Repeat::Valid {
        return reuse(table, out);
    }
    let mut count = [0u32; 256];
    if flags.suspect_uncompressible && src.len() >= 4096 * 10 {
        let mut m = 255;
        let begin = histogram(&mut count, &mut m, &src[..4096]);
        let mut m = 255;
        let end = histogram(&mut count, &mut m, &src[src.len() - 4096..]);
        if (begin + end) as usize <= ((2 * 4096) >> 7) + 4 {
            return Ok(None);
        }
    }
    let mut max = 255;
    let largest = histogram(&mut count, &mut max, src) as usize;
    if largest == src.len() {
        out.push(src[0]);
        return Ok(Some(1));
    }
    if largest <= (src.len() >> 7) + 4 {
        return Ok(None);
    }
    if *repeat == Repeat::Check && !table.as_ref().is_some_and(|t| t.valid_for(&count, max)) {
        *repeat = Repeat::None;
    }
    if flags.prefer_repeat && *repeat != Repeat::None {
        return reuse(table, out);
    }
    let log = optimal_log(MAX_LOG, src.len(), max, &count, flags.optimal_depth);
    let new = Table::build(&count, max, log);
    let mut description = Vec::new();
    let header = new.write(&mut description)?;
    if *repeat != Repeat::None {
        let old = table.as_ref().expect("a repeatable table").estimate(&count, max);
        let fresh = new.estimate(&count, max);
        if old <= header + fresh || header + 12 >= src.len() {
            return reuse(table, out);
        }
    }
    if header + 12 >= src.len() {
        return Ok(None);
    }
    *repeat = Repeat::None;
    out.extend_from_slice(&description);
    let size = new.compress_streams(src, four, header, out);
    *table = Some(new);
    if size.is_none() {
        out.truncate(start);
    }
    Ok(size)
}
