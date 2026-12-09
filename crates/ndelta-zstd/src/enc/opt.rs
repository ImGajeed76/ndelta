//! libzstd 1.5.7's binary-tree match finder and optimal parser (strategies btopt, btultra and
//! btultra2), reproduced decision for decision: the same tree, the same candidate matches,
//! the same prices and statistics, the same path.

use alloc::vec;
use alloc::vec::Vec;

use super::block::{Seq, Strategy, ll_bits, ll_code, ml_bits, ml_code};
use super::fse::high_bit;

/// Longest stretch the parser plans at once.
const OPT_NUM: u32 = 1 << 12;
const OPT_SIZE: usize = OPT_NUM as usize + 3;
const MAX_PRICE: i32 = 1 << 30;
/// Inputs this small are priced with fixed costs.
const PREDEF_THRESHOLD: usize = 8;
const BITCOST_ACCURACY: u32 = 8;
const BITCOST_MULTIPLIER: u32 = 1 << BITCOST_ACCURACY;
const LITFREQ_ADD: u32 = 2;

/// Compression parameters (libzstd's `ZSTD_compressionParameters`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    pub(crate) window_log: u32,
    pub(crate) chain_log: u32,
    pub(crate) hash_log: u32,
    pub(crate) search_log: u32,
    pub(crate) min_match: u32,
    pub(crate) target_length: u32,
    pub(crate) strategy: Strategy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriceType {
    Dynamic,
    Predef,
}

/// The parser's statistics, carried from block to block of a frame.
struct Stats {
    lit: [u32; 256],
    ll: [u32; 36],
    ml: [u32; 53],
    of: [u32; 32],
    lit_sum: u32,
    ll_sum: u32,
    ml_sum: u32,
    of_sum: u32,
    lit_base: u32,
    ll_base: u32,
    ml_base: u32,
    of_base: u32,
    price_type: PriceType,
    /// The weights of the frequencies above (at `level`), kept up to date as they change: a
    /// price is its base less its weight, worked out when asked for (base prices change
    /// with every sequence, so tables of prices would be rebuilt as often).
    lit_w: [u32; 256],
    ll_w: [u32; 36],
    of_w: [u32; 32],
    ml_w: [u32; 53],
    level: u32,
}

fn bit_weight(stat: u32) -> u32 {
    high_bit(stat + 1) * BITCOST_MULTIPLIER
}

fn frac_weight(raw: u32) -> u32 {
    let stat = raw + 1;
    let hb = high_bit(stat);
    hb * BITCOST_MULTIPLIER + ((stat << BITCOST_ACCURACY) >> hb)
}

#[inline]
fn weight(stat: u32, level: u32) -> u32 {
    if level > 0 { frac_weight(stat) } else { bit_weight(stat) }
}

fn downscale(table: &mut [u32], shift: u32, base1: bool) -> u32 {
    let mut sum = 0u32;
    for t in table.iter_mut() {
        let base = if base1 { 1 } else { u32::from(*t > 0) };
        *t = base + (*t >> shift);
        sum = sum.wrapping_add(*t);
    }
    sum
}

fn scale(table: &mut [u32], log_target: u32) -> u32 {
    let prev: u32 = table.iter().fold(0u32, |a, &b| a.wrapping_add(b));
    let factor = prev >> log_target;
    if factor <= 1 {
        return prev;
    }
    downscale(table, high_bit(factor), true)
}

impl Stats {
    fn new() -> Self {
        Self {
            lit: [0; 256],
            ll: [0; 36],
            ml: [0; 53],
            of: [0; 32],
            lit_sum: 0,
            ll_sum: 0,
            ml_sum: 0,
            of_sum: 0,
            lit_base: 0,
            ll_base: 0,
            ml_base: 0,
            of_base: 0,
            price_type: PriceType::Dynamic,
            lit_w: [0; 256],
            ll_w: [0; 36],
            of_w: [0; 32],
            ml_w: [0; 53],
            level: 0,
        }
    }

    fn set_base_prices(&mut self, level: u32) {
        self.lit_base = weight(self.lit_sum, level);
        self.ll_base = weight(self.ll_sum, level);
        self.ml_base = weight(self.ml_sum, level);
        self.of_base = weight(self.of_sum, level);
    }

    /// The base prices and every weight, after the frequencies changed wholesale.
    fn set_prices(&mut self, level: u32) {
        self.level = level;
        self.set_base_prices(level);
        for (w, &f) in self.lit_w.iter_mut().zip(&self.lit) {
            *w = weight(f, level);
        }
        for (w, &f) in self.ll_w.iter_mut().zip(&self.ll) {
            *w = weight(f, level);
        }
        for (w, &f) in self.of_w.iter_mut().zip(&self.of) {
            *w = weight(f, level);
        }
        for (w, &f) in self.ml_w.iter_mut().zip(&self.ml) {
            *w = weight(f, level);
        }
    }

    /// Statistics for a new block: seeded on the frame's first, scaled down after.
    fn rescale(&mut self, src: &[u8], level: u32) {
        self.price_type = PriceType::Dynamic;
        if self.ll_sum == 0 {
            if src.len() <= PREDEF_THRESHOLD {
                self.price_type = PriceType::Predef;
            }
            self.lit = [0; 256];
            for &b in src {
                self.lit[usize::from(b)] += 1;
            }
            self.lit_sum = downscale(&mut self.lit, 8, false);
            self.ll = [1; 36];
            self.ll[0] = 4;
            self.ll[1] = 2;
            self.ll_sum = self.ll.iter().sum();
            self.ml = [1; 53];
            self.ml_sum = 53;
            self.of = [1; 32];
            self.of[..11].copy_from_slice(&[6, 2, 1, 1, 2, 3, 4, 4, 4, 3, 2]);
            self.of_sum = self.of.iter().sum();
        } else {
            self.lit_sum = scale(&mut self.lit, 12);
            self.ll_sum = scale(&mut self.ll, 11);
            self.ml_sum = scale(&mut self.ml, 11);
            self.of_sum = scale(&mut self.of, 11);
        }
        self.set_prices(level);
    }

    #[inline]
    fn lit_length_price(&self, ll: u32, level: u32) -> u32 {
        if self.price_type == PriceType::Predef {
            return weight(ll, level);
        }
        if ll == crate::BLOCK_MAX as u32 {
            return BITCOST_MULTIPLIER + self.lit_length_price(ll - 1, level);
        }
        let code = ll_code(ll);
        (ll_bits(code) * BITCOST_MULTIPLIER).wrapping_add(self.ll_base).wrapping_sub(self.ll_w[code as usize])
    }

    /// The price of the literal `b`: the base price less its weight (at most the base less one
    /// bit), or six bits with fixed prices.
    #[inline]
    fn literal_price(&self, b: u8) -> u32 {
        if self.price_type == PriceType::Predef {
            return 6 * BITCOST_MULTIPLIER;
        }
        self.lit_base.wrapping_sub(self.lit_w[usize::from(b)].min(self.lit_base.wrapping_sub(BITCOST_MULTIPLIER)))
    }

    #[inline]
    fn match_price(&self, off_base: u32, len: u32, level: u32) -> u32 {
        let off_code = high_bit(off_base);
        let ml_base = len - 3;
        if self.price_type == PriceType::Predef {
            return weight(ml_base, level) + (16 + off_code) * BITCOST_MULTIPLIER;
        }
        let mut of_price = (off_code * BITCOST_MULTIPLIER).wrapping_add(self.of_base.wrapping_sub(self.of_w[off_code as usize]));
        if level < 2 && off_code >= 20 {
            of_price = of_price.wrapping_add((off_code - 19) * 2 * BITCOST_MULTIPLIER);
        }
        let ml = ml_code(ml_base);
        let ml_price = (ml_bits(ml) * BITCOST_MULTIPLIER).wrapping_add(self.ml_base.wrapping_sub(self.ml_w[ml as usize]));
        of_price.wrapping_add(ml_price).wrapping_add(BITCOST_MULTIPLIER / 5)
    }

    fn update(&mut self, literals: &[u8], off_base: u32, len: u32) {
        let level = self.level;
        for &b in literals {
            let b = usize::from(b);
            self.lit[b] += LITFREQ_ADD;
            self.lit_w[b] = weight(self.lit[b], level);
        }
        self.lit_sum = self.lit_sum.wrapping_add(literals.len() as u32 * LITFREQ_ADD);
        // Codes below 36, 32 and 53 (`min` and modulo, no-ops, so that no index needs a check).
        let (ll, of, ml) =
            ((ll_code(literals.len() as u32) as usize).min(35), high_bit(off_base) as usize % 32, (ml_code(len - 3) as usize).min(52));
        self.ll[ll] += 1;
        self.ll_w[ll] = weight(self.ll[ll], level);
        self.ll_sum += 1;
        self.of[of] += 1;
        self.of_w[of] = weight(self.of[of], level);
        self.of_sum += 1;
        self.ml[ml] += 1;
        self.ml_w[ml] = weight(self.ml[ml], level);
        self.ml_sum += 1;
    }
}

/// The repeat offsets after a sequence (libzstd's `ZSTD_updateRep`).
pub(crate) fn update_rep(rep: &mut [u32; 3], off_base: u32, ll0: bool) {
    if off_base > 3 {
        *rep = [off_base - 3, rep[0], rep[1]];
        return;
    }
    let code = off_base - 1 + u32::from(ll0);
    if code > 0 {
        let current = match code {
            1 => rep[1],
            2 => rep[2],
            _ => rep[0].wrapping_sub(1),
        };
        rep[2] = if code >= 2 { rep[1] } else { rep[2] };
        rep[1] = rep[0];
        rep[0] = current;
    }
}

fn new_rep(rep: [u32; 3], off_base: u32, ll0: bool) -> [u32; 3] {
    let mut r = rep;
    update_rep(&mut r, off_base, ll0);
    r
}

#[derive(Clone, Copy, Default)]
struct Cell {
    price: i32,
    off: u32,
    mlen: u32,
    litlen: u32,
    rep: [u32; 3],
}

#[derive(Clone, Copy, Default)]
struct Candidate {
    off: u32,
    len: u32,
}

/// No slot: where libzstd points at its dummy variable.
const NOWHERE: usize = usize::MAX;

/// The window, tables and statistics of one frame's compression.
pub(crate) struct MatchState {
    pub(crate) params: Params,
    /// Index of the input's byte 0 (libzstd's indices start at 2 where the window starts, and
    /// move on a restart; negative where the window starts later in the input).
    pub(crate) offset: i64,
    pub(crate) dict_limit: u32,
    pub(crate) low_limit: u32,
    pub(crate) next_to_update: u32,
    /// The hash table (dfast: of 8-byte hashes).
    pub(crate) hash: Vec<u32>,
    /// The binary tree (btopt and up) or the second hash table (dfast: short hashes).
    pub(crate) bt: Vec<u32>,
    hash3: Vec<u32>,
    hash_log3: u32,
    stats: Stats,
    /// Whether to make libzstd 1.5.6's choices where they differ from 1.5.7's (dfast).
    pub(crate) v156: bool,
    cells: Vec<Cell>,
    matches: Vec<Candidate>,
}

pub(crate) fn read32(d: &[u8], p: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&d[p..p + 4]);
    u32::from_le_bytes(b)
}

pub(crate) fn read64(d: &[u8], p: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&d[p..p + 8]);
    u64::from_le_bytes(b)
}

/// libzstd's hash of the `mls` bytes at `p` in `bits` bits.
pub(crate) fn hash(d: &[u8], p: usize, bits: u32, mls: u32) -> usize {
    match mls {
        5 => ((read64(d, p) << 24).wrapping_mul(889_523_592_379) >> (64 - bits)) as usize,
        6 => ((read64(d, p) << 16).wrapping_mul(227_718_039_650_203) >> (64 - bits)) as usize,
        7 => ((read64(d, p) << 8).wrapping_mul(58_295_818_150_454_627) >> (64 - bits)) as usize,
        8 => (read64(d, p).wrapping_mul(0xCF1B_BCDC_B7A5_6463) >> (64 - bits)) as usize,
        _ => (read32(d, p).wrapping_mul(2_654_435_761) >> (32 - bits)) as usize,
    }
}

fn hash3(d: &[u8], p: usize, bits: u32) -> usize {
    ((read32(d, p) << 8).wrapping_mul(506_832_829) >> (32 - bits)) as usize
}

/// Equal bytes at `a` and `b` (`b` before `a`), not past `end`.
#[inline]
pub(crate) fn count(data: &[u8], at: usize, back: usize, end: usize) -> usize {
    let a = &data[at..end];
    let b = &data[back..back + a.len()];
    let mut len = 0;
    for (x, y) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        let diff = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if diff != 0 {
            return len + (diff.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + a[len..].iter().zip(&b[len..]).take_while(|(x, y)| x == y).count()
}

impl MatchState {
    /// The bytes [`MatchState::new`] allocates for `params`.
    pub(crate) fn memory(params: Params) -> usize {
        let hash_log3 = if params.min_match == 3 { params.window_log.min(17) } else { 0 };
        let words = (1usize << params.hash_log) + (1usize << params.chain_log) + if hash_log3 > 0 { 1 << hash_log3 } else { 0 };
        words * size_of::<u32>() + OPT_SIZE * (size_of::<Cell>() + size_of::<Candidate>())
    }

    #[allow(clippy::disallowed_methods)] // match finder tables of 2^`hash_log` and 2^`chain_log` (the level's), `OPT_SIZE` cells
    pub(crate) fn new(params: Params) -> Self {
        let hash_log3 = if params.min_match == 3 { params.window_log.min(17) } else { 0 };
        Self {
            params,
            offset: 2,
            dict_limit: 2,
            low_limit: 2,
            next_to_update: 2,
            hash: vec![0; 1 << params.hash_log],
            bt: vec![0; 1 << params.chain_log],
            hash3: if hash_log3 > 0 { vec![0; 1 << hash_log3] } else { Vec::new() },
            hash_log3,
            stats: Stats::new(),
            v156: false,
            cells: vec![Cell::default(); OPT_SIZE],
            matches: vec![Candidate::default(); OPT_SIZE],
        }
    }

    /// The index of input position `pos`.
    #[inline]
    pub(crate) fn idx(&self, pos: usize) -> u32 {
        (pos as i64 + self.offset) as u32
    }

    /// The input position of index `idx`.
    #[inline]
    pub(crate) fn pos(&self, idx: u32) -> usize {
        (i64::from(idx) - self.offset) as usize
    }

    fn mls(&self) -> u32 {
        self.params.min_match.clamp(3, 6)
    }

    fn lowest_match_index(&self, curr: u32) -> u32 {
        let max = 1u32 << self.params.window_log;
        if curr - self.low_limit > max { curr - max } else { self.low_limit }
    }

    /// Adds position `ip` to the tree; returns how far to move on (libzstd's `ZSTD_insertBt1`).
    fn insert_bt1(&mut self, d: &[u8], ip: usize, iend: usize, target: u32, mls: u32) -> u32 {
        let h = hash(d, ip, self.params.hash_log, mls);
        let bt_mask = (1u32 << (self.params.chain_log - 1)) - 1;
        let mut match_index = self.hash[h];
        let (mut common_smaller, mut common_larger) = (0usize, 0usize);
        let curr = self.idx(ip);
        let bt_low = curr.saturating_sub(bt_mask);
        let mut smaller = 2 * (curr & bt_mask) as usize;
        let mut larger = smaller + 1;
        let window_low = self.lowest_match_index(target);
        let mut match_end = curr + 8 + 1;
        let mut best = 8usize;
        let mut compares = 1u32 << self.params.search_log;
        self.hash[h] = curr;
        while compares > 0 && match_index >= window_low {
            let next = 2 * (match_index & bt_mask) as usize;
            let mut len = common_smaller.min(common_larger);
            let m = self.pos(match_index);
            len += count(d, ip + len, m + len, iend);
            if len > best {
                best = len;
                if len as u32 > match_end - match_index {
                    match_end = match_index + len as u32;
                }
            }
            if ip + len == iend {
                break;
            }
            if d[m + len] < d[ip + len] {
                self.bt[smaller] = match_index;
                common_smaller = len;
                if match_index <= bt_low {
                    smaller = NOWHERE;
                    break;
                }
                smaller = next + 1;
                match_index = self.bt[next + 1];
            } else {
                self.bt[larger] = match_index;
                common_larger = len;
                if match_index <= bt_low {
                    larger = NOWHERE;
                    break;
                }
                larger = next;
                match_index = self.bt[next];
            }
            compares -= 1;
        }
        if smaller != NOWHERE {
            self.bt[smaller] = 0;
        }
        if larger != NOWHERE {
            self.bt[larger] = 0;
        }
        let positions = if best > 384 { (best as u32 - 384).min(192) } else { 0 };
        positions.max(match_end - (curr + 8))
    }

    fn update_tree(&mut self, d: &[u8], ip: usize, iend: usize, mls: u32) {
        let target = self.idx(ip);
        let mut idx = self.next_to_update;
        while idx < target {
            idx += self.insert_bt1(d, self.pos(idx), iend, target, mls);
        }
        self.next_to_update = target;
    }

    /// Fills `self.matches` with the candidates at `ip`, by increasing length (libzstd's
    /// `ZSTD_insertBtAndGetAllMatches`); returns how many.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn all_matches(&mut self, d: &[u8], next3: &mut u32, ip: usize, iend: usize, rep: &[u32; 3], ll0: bool, to_beat: u32, mls: u32) -> usize {
        if self.idx(ip) < self.next_to_update {
            return 0;
        }
        self.update_tree(d, ip, iend, mls);
        let sufficient = self.params.target_length.min(OPT_NUM - 1) as usize;
        let curr = self.idx(ip);
        let min_match = if mls == 3 { 3 } else { 4 };
        let h = hash(d, ip, self.params.hash_log, mls);
        let mut match_index = self.hash[h];
        let bt_mask = (1u32 << (self.params.chain_log - 1)) - 1;
        let (mut common_smaller, mut common_larger) = (0usize, 0usize);
        let bt_low = curr.saturating_sub(bt_mask);
        let window_low = self.lowest_match_index(curr);
        let match_low = if window_low != 0 { window_low } else { 1 };
        let mut smaller = 2 * (curr & bt_mask) as usize;
        let mut larger = smaller + 1;
        let mut match_end = curr + 8 + 1;
        let mut n = 0usize;
        let mut compares = 1u32 << self.params.search_log;
        let mut best = to_beat as usize - 1;
        let min_bytes = |p: usize| if min_match == 3 { read32(d, p) << 8 } else { read32(d, p) };

        let ll0u = u32::from(ll0);
        for code in ll0u..3 + ll0u {
            let rep_offset = if code == 3 { rep[0].wrapping_sub(1) } else { rep[code as usize] };
            let rep_index = curr.wrapping_sub(rep_offset);
            let mut rep_len = 0usize;
            if rep_offset.wrapping_sub(1) < curr - self.dict_limit
                && rep_index >= window_low
                && min_bytes(ip) == min_bytes(ip - rep_offset as usize)
            {
                rep_len = count(d, ip + min_match, ip + min_match - rep_offset as usize, iend) + min_match;
            }
            if rep_len > best {
                best = rep_len;
                self.matches[n] = Candidate { off: code - ll0u + 1, len: rep_len as u32 };
                n += 1;
                if rep_len > sufficient || ip + rep_len == iend {
                    return n;
                }
            }
        }

        if mls == 3 && best < 3 {
            let index3 = self.insert_hash3(d, next3, ip);
            if index3 >= match_low && curr - index3 < 1 << 18 {
                let len = count(d, ip, self.pos(index3), iend);
                if len >= 3 {
                    best = len;
                    self.matches[0] = Candidate { off: curr - index3 + 3, len: len as u32 };
                    n = 1;
                    if len > sufficient || ip + len == iend {
                        self.next_to_update = curr + 1;
                        return 1;
                    }
                }
            }
        }

        self.hash[h] = curr;
        while compares > 0 && match_index >= match_low {
            let next = 2 * (match_index & bt_mask) as usize;
            let mut len = common_smaller.min(common_larger);
            let m = self.pos(match_index);
            len += count(d, ip + len, m + len, iend);
            if len > best {
                if len as u32 > match_end - match_index {
                    match_end = match_index + len as u32;
                }
                best = len;
                self.matches[n] = Candidate { off: curr - match_index + 3, len: len as u32 };
                n += 1;
                if len > OPT_NUM as usize || ip + len == iend {
                    break;
                }
            }
            if d[m + len] < d[ip + len] {
                self.bt[smaller] = match_index;
                common_smaller = len;
                if match_index <= bt_low {
                    smaller = NOWHERE;
                    break;
                }
                smaller = next + 1;
                match_index = self.bt[next + 1];
            } else {
                self.bt[larger] = match_index;
                common_larger = len;
                if match_index <= bt_low {
                    larger = NOWHERE;
                    break;
                }
                larger = next;
                match_index = self.bt[next];
            }
            compares -= 1;
        }
        if smaller != NOWHERE {
            self.bt[smaller] = 0;
        }
        if larger != NOWHERE {
            self.bt[larger] = 0;
        }
        self.next_to_update = match_end - 8;
        n
    }

    fn insert_hash3(&mut self, d: &[u8], next3: &mut u32, ip: usize) -> u32 {
        let target = self.idx(ip);
        let mut idx = *next3;
        while idx < target {
            let h = hash3(d, self.pos(idx), self.hash_log3);
            self.hash3[h] = idx;
            idx += 1;
        }
        *next3 = target;
        self.hash3[hash3(d, ip, self.hash_log3)]
    }

    /// Parses the block `d[start..end]` (libzstd's `ZSTD_compressBlock_opt_generic`) into
    /// `seqs` and `literals`, updating `rep`.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    #[allow(clippy::disallowed_methods)] // one block's literals and sequences: 128 KiB of data at most
    fn parse(&mut self, d: &[u8], start: usize, end: usize, rep: &mut [u32; 3], level: u32, seqs: &mut Vec<Seq>, literals: &mut Vec<u8>) {
        let mut ip = start;
        let mut anchor = start;
        let ilimit = end.saturating_sub(8);
        let prefix_start = self.pos(self.dict_limit);
        let sufficient = self.params.target_length.min(OPT_NUM - 1);
        let min_match = if self.params.min_match == 3 { 3 } else { 4 };
        let mls = self.mls();
        let mut next3 = self.next_to_update;
        self.stats.rescale(&d[start..end], level);
        if ip == prefix_start {
            ip += 1;
        }
        let mut cells = core::mem::take(&mut self.cells);
        'outer: while ip < ilimit {
            let mut last_pos;
            let mut cur;
            let last_stretch;
            'search: {
                let litlen = (ip - anchor) as u32;
                let n = self.all_matches(d, &mut next3, ip, end, rep, litlen == 0, min_match, mls);
                if n == 0 {
                    ip += 1;
                    continue 'outer;
                }
                cells[0] = Cell { price: self.stats.lit_length_price(litlen, level) as i32, off: cells[0].off, mlen: 0, litlen, rep: *rep };
                let longest = self.matches[n - 1];
                if longest.len > sufficient {
                    last_stretch = Cell { litlen: 0, mlen: longest.len, off: longest.off, ..Cell::default() };
                    cur = 0;
                    last_pos = longest.len;
                    break 'search;
                }
                let mut pos = 1u32;
                while pos < min_match {
                    cells[pos as usize].price = MAX_PRICE;
                    cells[pos as usize].mlen = 0;
                    cells[pos as usize].litlen = litlen + pos;
                    pos += 1;
                }
                for k in 0..n {
                    let Candidate { off, len } = self.matches[k];
                    while pos <= len {
                        let price = cells[0].price + self.stats.match_price(off, pos, level) as i32;
                        let c = &mut cells[pos as usize];
                        c.mlen = pos;
                        c.off = off;
                        c.litlen = 0;
                        c.price = price + self.stats.lit_length_price(0, level) as i32;
                        pos += 1;
                    }
                }
                last_pos = pos - 1;
                cells[pos as usize].price = MAX_PRICE;

                cur = 1;
                while cur <= last_pos {
                    let inr = ip + cur as usize;
                    let c = cur as usize;
                    {
                        let litlen = cells[c - 1].litlen + 1;
                        let price = cells[c - 1].price
                            + self.stats.literal_price(d[ip + c - 1]) as i32
                            + self.ll_inc(litlen, level);
                        if price <= cells[c].price {
                            let prev_match = cells[c];
                            cells[c] = cells[c - 1];
                            cells[c].litlen = litlen;
                            cells[c].price = price;
                            if level >= 1 && prev_match.litlen == 0 && self.ll_inc(1, level) < 0 && ip + c < end {
                                let lit = self.stats.literal_price(d[ip + c]) as i32;
                                let with1 = prev_match.price + lit + self.ll_inc(1, level);
                                let with_more = price + lit + self.ll_inc(litlen + 1, level);
                                if with1 < with_more && with1 < cells[c + 1].price {
                                    let prev = c - prev_match.mlen as usize;
                                    let reps = new_rep(cells[prev].rep, prev_match.off, cells[prev].litlen == 0);
                                    cells[c + 1] = prev_match;
                                    cells[c + 1].rep = reps;
                                    cells[c + 1].litlen = 1;
                                    cells[c + 1].price = with1;
                                    if last_pos < cur + 1 {
                                        last_pos = cur + 1;
                                    }
                                }
                            }
                        }
                    }
                    if cells[c].litlen == 0 {
                        let prev = c - cells[c].mlen as usize;
                        cells[c].rep = new_rep(cells[prev].rep, cells[c].off, cells[prev].litlen == 0);
                    }
                    if inr > ilimit {
                        cur += 1;
                        continue;
                    }
                    if cur == last_pos {
                        break;
                    }
                    if level == 0 && cells[c + 1].price <= cells[c].price + (BITCOST_MULTIPLIER / 2) as i32 {
                        cur += 1;
                        continue;
                    }
                    let ll0 = cells[c].litlen == 0;
                    let base_price = cells[c].price + self.stats.lit_length_price(0, level) as i32;
                    let reps = cells[c].rep;
                    let n = self.all_matches(d, &mut next3, inr, end, &reps, ll0, min_match, mls);
                    if n == 0 {
                        cur += 1;
                        continue;
                    }
                    let longest = self.matches[n - 1];
                    if longest.len > sufficient || cur + longest.len >= OPT_NUM || ip + c + longest.len as usize >= end {
                        last_stretch = Cell { mlen: longest.len, off: longest.off, litlen: 0, ..Cell::default() };
                        last_pos = cur + longest.len;
                        break 'search;
                    }
                    for k in 0..n {
                        let Candidate { off, len: last_ml } = self.matches[k];
                        let start_ml = if k > 0 { self.matches[k - 1].len + 1 } else { min_match };
                        let mut mlen = last_ml;
                        while mlen >= start_ml {
                            let pos = cur + mlen;
                            let price = base_price + self.stats.match_price(off, mlen, level) as i32;
                            if pos > last_pos || price < cells[pos as usize].price {
                                while last_pos < pos {
                                    last_pos += 1;
                                    cells[last_pos as usize].price = MAX_PRICE;
                                    cells[last_pos as usize].litlen = 1;
                                }
                                let p = &mut cells[pos as usize];
                                p.mlen = mlen;
                                p.off = off;
                                p.litlen = 0;
                                p.price = price;
                            } else if level == 0 {
                                break;
                            }
                            mlen -= 1;
                        }
                    }
                    cells[last_pos as usize + 1].price = MAX_PRICE;
                    cur += 1;
                }
                last_stretch = cells[last_pos as usize];
                cur = last_pos - last_stretch.mlen;
            }

            // The shortest path.
            if last_stretch.mlen == 0 {
                ip += last_pos as usize;
                continue;
            }
            if last_stretch.litlen == 0 {
                *rep = new_rep(cells[cur as usize].rep, last_stretch.off, cells[cur as usize].litlen == 0);
            } else {
                *rep = last_stretch.rep;
                cur -= last_stretch.litlen;
            }
            let store_end = cur as usize + 2;
            let mut store_start;
            let mut stretch_pos = cur as usize;
            if last_stretch.litlen > 0 {
                cells[store_end].litlen = last_stretch.litlen;
                cells[store_end].mlen = 0;
                cells[store_end - 1] = last_stretch;
            }
            cells[store_end] = last_stretch;
            store_start = store_end;
            loop {
                let next = cells[stretch_pos];
                cells[store_start].litlen = next.litlen;
                if next.mlen == 0 {
                    break;
                }
                store_start -= 1;
                cells[store_start] = next;
                stretch_pos -= (next.litlen + next.mlen) as usize;
            }
            for p in store_start..=store_end {
                let Cell { litlen, mlen, off, .. } = cells[p];
                if mlen == 0 {
                    ip = anchor + litlen as usize;
                    continue;
                }
                let lits = &d[anchor..anchor + litlen as usize];
                self.stats.update(lits, off, mlen);
                literals.extend_from_slice(lits);
                seqs.push(Seq { lit_len: litlen, off_base: off, match_len: mlen });
                anchor += (litlen + mlen) as usize;
                ip = anchor;
            }
            self.stats.set_base_prices(level);
        }
        self.cells = cells;
        literals.extend_from_slice(&d[anchor..end]);
    }

    /// The price change of one more literal in a run of `litlen`.
    fn ll_inc(&self, litlen: u32, level: u32) -> i32 {
        self.stats.lit_length_price(litlen, level) as i32 - self.stats.lit_length_price(litlen - 1, level) as i32
    }

    /// Parses the block `d[start..end]` with the strategy's parser; the block must be at
    /// least 7 bytes and follow the previous one.
    pub(crate) fn compress_block(&mut self, d: &[u8], start: usize, end: usize, rep: &mut [u32; 3]) -> (Vec<Seq>, Vec<u8>) {
        let curr = self.idx(start);
        // Limited update after a very long match.
        if curr > self.next_to_update + 384 {
            self.next_to_update = curr - 192u32.min(curr - self.next_to_update - 384);
        }
        let mut seqs = Vec::new();
        let mut literals = Vec::new();
        match self.params.strategy {
            Strategy::DFast => self.double_fast(d, start, end, rep, &mut seqs, &mut literals),
            Strategy::BtOpt => self.parse(d, start, end, rep, 0, &mut seqs, &mut literals),
            Strategy::BtUltra => self.parse(d, start, end, rep, 2, &mut seqs, &mut literals),
            _ => {
                if self.stats.ll_sum == 0 && self.dict_limit == self.low_limit && curr == self.dict_limit && end - start > PREDEF_THRESHOLD {
                    // A first pass over the frame's first block, for its statistics only.
                    let mut tmp = *rep;
                    let (mut s, mut l) = (Vec::new(), Vec::new());
                    self.parse(d, start, end, &mut tmp, 2, &mut s, &mut l);
                    let size = (end - start) as u32;
                    self.offset += i64::from(size);
                    self.dict_limit += size;
                    self.low_limit = self.dict_limit;
                    self.next_to_update = self.dict_limit;
                }
                self.parse(d, start, end, rep, 2, &mut seqs, &mut literals);
            }
        }
        (seqs, literals)
    }

    /// Starts the window at `d[start..end]`, a prefix of what follows, its positions in the tree
    /// (libzstd's `ZSTD_loadDictionaryContent` for raw content, as each job but the first of
    /// its multithreaded compression starts).
    pub(crate) fn load_prefix(&mut self, d: &[u8], start: usize, end: usize) {
        self.offset = 2 - start as i64;
        let p = &self.params;
        // As much as the tables index (1.5.6: below btultra only, by another rule).
        let max = if !self.v156 {
            1usize << (p.hash_log + 3).max(p.chain_log + 1).min(31)
        } else if p.strategy < Strategy::BtUltra {
            8usize << p.hash_log.max(p.chain_log).min(28)
        } else {
            usize::MAX
        };
        let from = if end - start > max { end - max } else { start };
        self.next_to_update = self.idx(from);
        if end - from <= 8 {
            return;
        }
        if self.params.strategy == Strategy::DFast {
            self.fill_double_hash(d, end);
        } else {
            // The tree is filled with the minimum match as given (libzstd's `ZSTD_updateTree`).
            self.update_tree(d, end - 8, end, self.params.min_match);
        }
        // The prefix's last 8 positions are never inserted.
        self.next_to_update = self.idx(end);
    }

    /// Moves the window's low end up to `max` before `block_start` (libzstd's
    /// `ZSTD_window_enforceMaxDist`, without dictionaries).
    pub(crate) fn enforce_max_dist(&mut self, block_start: usize) {
        let max = 1u32 << self.params.window_log;
        let end = self.idx(block_start);
        if end > max {
            let low = end - max;
            if self.low_limit < low {
                self.low_limit = low;
            }
            if self.dict_limit < self.low_limit {
                self.dict_limit = self.low_limit;
            }
        }
        if self.next_to_update < self.low_limit {
            self.next_to_update = self.low_limit;
        }
    }
}
