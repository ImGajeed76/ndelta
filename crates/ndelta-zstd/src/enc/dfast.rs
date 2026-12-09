//! libzstd 1.5.7's double-fast match finder (strategy dfast, levels 3 and 4): a hash table
//! of 8-byte hashes and one of short hashes, a step that grows over unmatched data, and the
//! first repeat offset tried one byte ahead.

use alloc::vec::Vec;

use super::block::Seq;
use super::opt::{MatchState, count, hash, read32, read64};

/// Positions searched before the step grows by one.
const STEP_INCREASE: usize = 1 << 8;

impl MatchState {
    /// The lowest index a match may start at for a block ending at index `curr` (libzstd's
    /// `ZSTD_getLowestPrefixIndex`, without dictionaries).
    fn lowest_prefix_index(&self, curr: u32) -> u32 {
        let max = 1u32 << self.params.window_log;
        if curr - self.dict_limit > max { curr - max } else { self.dict_limit }
    }

    /// Fills both tables from `next_to_update` to `end` with every third position (libzstd's
    /// `ZSTD_fillDoubleHashTable` for a context, loading a prefix fast).
    pub(crate) fn fill_double_hash(&mut self, d: &[u8], end: usize) {
        let (long_bits, short_bits, mls) = (self.params.hash_log, self.params.chain_log, self.params.min_match);
        let last = end - 8;
        let mut ip = self.pos(self.next_to_update);
        while ip + 2 <= last {
            let curr = self.idx(ip);
            self.bt[hash(d, ip, short_bits, mls)] = curr;
            self.hash[hash(d, ip, long_bits, 8)] = curr;
            ip += 3;
        }
    }

    /// Parses `d[start..end]` (libzstd's `ZSTD_compressBlock_doubleFast_noDict_generic`).
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::disallowed_methods)] // one block's literals and sequences: 128 KiB of data at most
    pub(crate) fn double_fast(&mut self, d: &[u8], start: usize, end: usize, rep: &mut [u32; 3], seqs: &mut Vec<Seq>, literals: &mut Vec<u8>) {
        let (long_bits, short_bits) = (self.params.hash_log, self.params.chain_log);
        let mls = self.params.min_match.clamp(4, 7);
        let end_index = self.idx(end);
        let prefix_lowest_index = self.lowest_prefix_index(end_index);
        let prefix_lowest = self.pos(prefix_lowest_index);
        let ilimit = end.saturating_sub(8);
        let (mut offset_1, mut offset_2) = (rep[0], rep[1]);
        let (mut saved_1, mut saved_2) = (0u32, 0u32);
        let mut anchor = start;
        let mut ip = start;
        let store = |seqs: &mut Vec<Seq>, literals: &mut Vec<u8>, anchor: usize, ip: usize, off_base: u32, len: usize| {
            literals.extend_from_slice(&d[anchor..ip]);
            seqs.push(Seq { lit_len: (ip - anchor) as u32, off_base, match_len: len as u32 });
        };
        if ip == prefix_lowest {
            ip += 1;
        }
        {
            let current = self.idx(ip);
            let max_rep = current - self.lowest_prefix_index(current);
            if offset_2 > max_rep {
                saved_2 = offset_2;
                offset_2 = 0;
            }
            if offset_1 > max_rep {
                saved_1 = offset_1;
                offset_1 = 0;
            }
        }
        'outer: loop {
            let mut step = 1usize;
            let mut next_step = ip + STEP_INCREASE;
            let mut ip1 = ip + step;
            if ip1 > ilimit {
                break 'outer;
            }
            let mut long_hash = hash(d, ip, long_bits, 8);
            let mut long_idx = self.hash[long_hash];
            let mut curr;
            let mut next_long_hash;
            let mut next_long_idx;
            let (mut match_start, mut length, offset): (usize, usize, u32);
            // The search, one position at a time; it ends with a match (or the block's end).
            'search: {
                loop {
                    let short_hash = hash(d, ip, short_bits, mls);
                    let short_idx = self.bt[short_hash];
                    curr = self.idx(ip);
                    self.hash[long_hash] = curr;
                    self.bt[short_hash] = curr;
                    if offset_1 > 0 && read32(d, ip + 1 - offset_1 as usize) == read32(d, ip + 1) {
                        let len = count(d, ip + 5, ip + 5 - offset_1 as usize, end) + 4;
                        ip += 1;
                        store(seqs, literals, anchor, ip, 1, len);
                        ip += len;
                        anchor = ip;
                        // Straight to the insertions after a stored match.
                        self.after_match(d, (curr, ip, ilimit, end), (&mut offset_1, &mut offset_2), (seqs, &mut anchor), mls);
                        ip = anchor;
                        continue 'outer;
                    }
                    next_long_hash = hash(d, ip1, long_bits, 8);
                    // 1.5.6 wants candidates above the lowest index, 1.5.7 at it or above.
                    let low = prefix_lowest_index + u32::from(self.v156);
                    if long_idx >= low {
                        let m = self.pos(long_idx);
                        if read64(d, m) == read64(d, ip) {
                            length = count(d, ip + 8, m + 8, end) + 8;
                            offset = (ip - m) as u32;
                            match_start = m;
                            while ip > anchor && match_start > prefix_lowest && d[ip - 1] == d[match_start - 1] {
                                ip -= 1;
                                match_start -= 1;
                                length += 1;
                            }
                            break 'search;
                        }
                    }
                    next_long_idx = self.hash[next_long_hash];
                    if short_idx >= low {
                        let m = self.pos(short_idx);
                        if read32(d, m) == read32(d, ip) {
                            // A short match: is there a longer one a byte later? (1.5.6 takes a
                            // long match there whatever its length.)
                            let long_next = (next_long_idx > prefix_lowest_index)
                                .then(|| self.pos(next_long_idx))
                                .filter(|&m1| read64(d, m1) == read64(d, ip1));
                            let mut off;
                            match long_next {
                                Some(m1) if self.v156 => {
                                    ip = ip1;
                                    length = count(d, ip + 8, m1 + 8, end) + 8;
                                    off = (ip - m1) as u32;
                                    match_start = m1;
                                }
                                _ => {
                                    length = count(d, ip + 4, m + 4, end) + 4;
                                    off = (ip - m) as u32;
                                    match_start = m;
                                    if let Some(m1) = long_next {
                                        let l1 = count(d, ip1 + 8, m1 + 8, end) + 8;
                                        if l1 > length {
                                            ip = ip1;
                                            length = l1;
                                            off = (ip - m1) as u32;
                                            match_start = m1;
                                        }
                                    }
                                }
                            }
                            while ip > anchor && match_start > prefix_lowest && d[ip - 1] == d[match_start - 1] {
                                ip -= 1;
                                match_start -= 1;
                                length += 1;
                            }
                            offset = off;
                            break 'search;
                        }
                    }
                    if ip1 >= next_step {
                        step += 1;
                        next_step += STEP_INCREASE;
                    }
                    ip = ip1;
                    ip1 += step;
                    long_hash = next_long_hash;
                    long_idx = next_long_idx;
                    if ip1 > ilimit {
                        break 'outer;
                    }
                }
            }
            offset_2 = offset_1;
            offset_1 = offset;
            if step < 4 {
                self.hash[next_long_hash] = self.idx(ip1);
            }
            store(seqs, literals, anchor, ip, offset + 3, length);
            ip += length;
            anchor = ip;
            self.after_match(d, (curr, ip, ilimit, end), (&mut offset_1, &mut offset_2), (seqs, &mut anchor), mls);
            ip = anchor;
        }
        if saved_1 != 0 && offset_1 != 0 {
            saved_2 = saved_1;
        }
        rep[0] = if offset_1 != 0 { offset_1 } else { saved_1 };
        rep[1] = if offset_2 != 0 { offset_2 } else { saved_2 };
        literals.extend_from_slice(&d[anchor..end]);
    }

    /// After a stored match ending at `ip`: the complementary insertions and the immediate
    /// repeats of the second offset.
    #[allow(clippy::type_complexity)]
    #[allow(clippy::disallowed_methods)] // one block's literals and sequences: 128 KiB of data at most
    fn after_match(
        &mut self,
        d: &[u8],
        (curr, ip, ilimit, end): (u32, usize, usize, usize),
        (offset_1, offset_2): (&mut u32, &mut u32),
        (seqs, anchor): (&mut Vec<Seq>, &mut usize),
        mls: u32,
    ) {
        let (long_bits, short_bits) = (self.params.hash_log, self.params.chain_log);
        let mut ip = ip;
        if ip <= ilimit {
            let insert = curr + 2;
            let at = self.pos(insert);
            self.hash[hash(d, at, long_bits, 8)] = insert;
            self.hash[hash(d, ip - 2, long_bits, 8)] = self.idx(ip - 2);
            self.bt[hash(d, at, short_bits, mls)] = insert;
            self.bt[hash(d, ip - 1, short_bits, mls)] = self.idx(ip - 1);
            while ip <= ilimit && *offset_2 > 0 && read32(d, ip) == read32(d, ip - *offset_2 as usize) {
                let len = count(d, ip + 4, ip + 4 - *offset_2 as usize, end) + 4;
                core::mem::swap(offset_1, offset_2);
                self.bt[hash(d, ip, short_bits, mls)] = self.idx(ip);
                self.hash[hash(d, ip, long_bits, 8)] = self.idx(ip);
                seqs.push(Seq { lit_len: 0, off_base: 1, match_len: len as u32 });
                ip += len;
                *anchor = ip;
            }
        }
        *anchor = ip;
    }
}
