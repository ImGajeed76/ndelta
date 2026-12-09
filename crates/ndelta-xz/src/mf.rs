//! liblzma's match finders over a whole input: hash chains (3 or 4 hashed bytes) and binary
//! trees (4 hashed bytes), with their exact hashing, depth limits and position offsets, so
//! that they find the same matches.

use alloc::vec;
use alloc::vec::Vec;

use crate::check::crc32_table;
use crate::lzma::MATCH_LEN_MAX;

const HASH_2_SIZE: u32 = 1 << 10;
const HASH_3_SIZE: u32 = 1 << 16;
const HASH_2_MASK: u32 = HASH_2_SIZE - 1;
const HASH_3_MASK: u32 = HASH_3_SIZE - 1;
const FIX_3_HASH_SIZE: u32 = HASH_2_SIZE;
const FIX_4_HASH_SIZE: u32 = HASH_2_SIZE + HASH_3_SIZE;
const EMPTY: u32 = 0;

/// Which match finder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Hc3,
    Hc4,
    Bt4,
}

impl Kind {
    pub(crate) fn hash_bytes(self) -> u32 {
        match self {
            Kind::Hc3 => 3,
            Kind::Hc4 | Kind::Bt4 => 4,
        }
    }
}

/// A match: its length and distance minus one.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Match {
    pub(crate) len: u32,
    pub(crate) dist: u32,
}

pub(crate) struct MatchFinder<'a> {
    /// The input.
    pub(crate) data: &'a [u8],
    /// The next position to search (liblzma's `read_pos`, here an index into `data`).
    pub(crate) read_pos: usize,
    /// Positions searched but not yet coded.
    pub(crate) read_ahead: u32,
    /// Added to positions in the tables (liblzma starts it at the cyclic size, so that empty
    /// entries, 0, are out of range).
    offset: u32,
    hash: Vec<u32>,
    son: Vec<u32>,
    cyclic_pos: u32,
    cyclic_size: u32,
    hash_mask: u32,
    depth: u32,
    pub(crate) nice_len: u32,
    kind: Kind,
}

/// The hash mask and the hash tables' entries of a match finder of `kind` and `dict_size`.
fn hash_params(kind: Kind, dict_size: u32) -> (u32, u32) {
    let hash_bytes = kind.hash_bytes();
    let mut hs = dict_size - 1;
    hs |= hs >> 1;
    hs |= hs >> 2;
    hs |= hs >> 4;
    hs |= hs >> 8;
    hs >>= 1;
    hs |= 0xFFFF;
    if hs > 1 << 24 {
        if hash_bytes == 3 {
            hs = (1 << 24) - 1;
        } else {
            hs >>= 1;
        }
    }
    let mut hash_count = hs + 1 + HASH_2_SIZE;
    if hash_bytes > 3 {
        hash_count += HASH_3_SIZE;
    }
    (hs, hash_count)
}

impl<'a> MatchFinder<'a> {
    /// Bytes the tables of a match finder over `len` input bytes take.
    pub(crate) fn memory(kind: Kind, dict_size: u32, len: usize) -> usize {
        let cyclic = dict_size.min(u32::try_from(len).unwrap_or(u32::MAX)) as usize + 1;
        let sons = if kind == Kind::Bt4 { 2 * cyclic } else { cyclic };
        (sons + hash_params(kind, dict_size).1 as usize) * 4
    }

    #[allow(clippy::disallowed_methods)] // hash and son tables of the dictionary's size (`memory()` counts them, the caller's limit)
    pub(crate) fn new(data: &'a [u8], kind: Kind, dict_size: u32, nice_len: u32, depth: u32) -> Self {
        let hash_bytes = kind.hash_bytes();
        let nice_len = nice_len.max(hash_bytes);
        let is_bt = kind == Kind::Bt4;
        let (hash_mask, hash_count) = hash_params(kind, dict_size);
        // Positions never wrap in a cyclic buffer longer than the input: the same matches with
        // less memory than the dictionary size (only the hash size follows the dictionary).
        let cyclic_size = dict_size.min(u32::try_from(data.len()).unwrap_or(u32::MAX)) + 1;
        let sons = if is_bt { cyclic_size as usize * 2 } else { cyclic_size as usize };
        let depth = if depth != 0 {
            depth
        } else if is_bt {
            16 + nice_len / 2
        } else {
            4 + nice_len / 4
        };
        #[cfg(test)]
        setup::add(hash_count as usize + sons);
        Self {
            data,
            read_pos: 0,
            read_ahead: 0,
            offset: cyclic_size,
            hash: vec![EMPTY; hash_count as usize],
            son: vec![EMPTY; sons],
            cyclic_pos: 0,
            cyclic_size,
            hash_mask,
            depth,
            nice_len,
            kind,
        }
    }

    /// Takes `data`, the next block of a stream, with the same settings (`dict_size` among
    /// them): the match finder [`MatchFinder::new`] makes for it (every entry empty, the same
    /// sizes, offset and cyclic size), from the tables of the last block. The hash table follows
    /// the dictionary, not the block (4 MiB and more from preset 2): made again for each block,
    /// it made a stream of tiny blocks cost seconds (C11, item 4). Only the entries the last
    /// block can have written are cleared, those at the hashes of its positions (computed
    /// again), or the whole table where that costs less; the cyclic buffer follows the block,
    /// and is cleared, or made again at another block's size.
    #[allow(clippy::disallowed_methods)] // hash and son tables of the dictionary's size (`memory()` counts them, the caller's limit)
    pub(crate) fn next_block(&mut self, data: &'a [u8], dict_size: u32) {
        // A position takes three hashes and clears scattered entries, about what clearing 16
        // entries in one pass over the table takes: past a sixteenth of the table, one pass.
        const PASS_PER_POSITION: usize = 16;
        // Entries are written only at positions with `hash_bytes` bytes left (`find_raw`,
        // `skip_one`), at the slots of their hashes; normalizing keeps an entry in its slot.
        let positions = (self.data.len() + 1).saturating_sub(self.kind.hash_bytes() as usize);
        if positions.saturating_mul(PASS_PER_POSITION) < self.hash.len() {
            for at in 0..positions {
                self.read_pos = at;
                let (h2, h3, hv) = self.hashes();
                self.hash[h2 as usize] = EMPTY;
                if self.kind == Kind::Hc3 {
                    self.hash[(FIX_3_HASH_SIZE + hv) as usize] = EMPTY;
                } else {
                    self.hash[(FIX_3_HASH_SIZE + h3) as usize] = EMPTY;
                    self.hash[(FIX_4_HASH_SIZE + hv) as usize] = EMPTY;
                }
            }
            #[cfg(test)]
            setup::add(positions * if self.kind == Kind::Hc3 { 2 } else { 3 });
        } else {
            self.hash.fill(EMPTY);
            #[cfg(test)]
            setup::add(self.hash.len());
        }
        let cyclic_size = dict_size.min(u32::try_from(data.len()).unwrap_or(u32::MAX)) + 1;
        let sons = if self.kind == Kind::Bt4 { cyclic_size as usize * 2 } else { cyclic_size as usize };
        if self.son.len() == sons {
            self.son.fill(EMPTY);
        } else {
            // The old buffer goes first: no more memory than a new match finder's.
            self.son = Vec::new();
            self.son = vec![EMPTY; sons];
        }
        #[cfg(test)]
        setup::add(sons);
        self.data = data;
        self.read_pos = 0;
        self.read_ahead = 0;
        self.offset = cyclic_size;
        self.cyclic_pos = 0;
        self.cyclic_size = cyclic_size;
    }

    /// Tests: whether this match finder is in the state `other` is in, every entry of its
    /// tables alike, and its tables all empty.
    #[cfg(test)]
    pub(crate) fn same_and_empty(&self, other: &Self) -> bool {
        core::ptr::eq(self.data, other.data)
            && (self.read_pos, self.read_ahead, self.offset, self.cyclic_pos, self.cyclic_size) == (other.read_pos, other.read_ahead, other.offset, other.cyclic_pos, other.cyclic_size)
            && (self.hash_mask, self.depth, self.nice_len, self.kind) == (other.hash_mask, other.depth, other.nice_len, other.kind)
            && self.hash == other.hash
            && self.son == other.son
            && self.hash.iter().chain(&self.son).all(|&h| h == EMPTY)
    }

    /// Bytes after `read_pos`.
    #[inline(always)]
    pub(crate) fn avail(&self) -> usize {
        self.data.len() - self.read_pos
    }

    /// The byte `back` before `read_pos` plus `at` (`at` may go past the end: 0 there).
    #[inline(always)]
    pub(crate) fn byte(&self, at: usize) -> u8 {
        self.data.get(at).copied().unwrap_or(0)
    }

    /// The length of the common prefix of the data at `a` and `b`, from `len`, at most `limit`.
    #[inline(always)]
    pub(crate) fn common(&self, a: usize, b: usize, len: u32, limit: u32) -> u32 {
        let mut len = len;
        // Eight bytes at a time while both reads stay inside the input.
        let word = |at: usize| self.data.get(at..).and_then(<[u8]>::first_chunk::<8>).map(|w| u64::from_le_bytes(*w));
        while len + 8 <= limit {
            let (Some(x), Some(y)) = (word(a + len as usize), word(b + len as usize)) else {
                break;
            };
            let diff = x ^ y;
            if diff != 0 {
                return len + diff.trailing_zeros() / 8;
            }
            len += 8;
        }
        while len < limit && self.byte(a + len as usize) == self.byte(b + len as usize) {
            len += 1;
        }
        len
    }

    fn move_pos(&mut self) {
        self.cyclic_pos += 1;
        if self.cyclic_pos == self.cyclic_size {
            self.cyclic_pos = 0;
        }
        self.read_pos += 1;
        if (self.read_pos as u32).wrapping_add(self.offset) == u32::MAX {
            self.normalize();
        }
    }

    /// Lowers every stored position when positions would overflow (inputs near 4 GiB).
    fn normalize(&mut self) {
        let sub = u32::MAX - self.cyclic_size;
        for h in self.hash.iter_mut().chain(self.son.iter_mut()) {
            *h = if *h <= sub { EMPTY } else { *h - sub };
        }
        self.offset = self.offset.wrapping_sub(sub);
    }

    #[inline(always)]
    fn pos(&self) -> u32 {
        (self.read_pos as u32).wrapping_add(self.offset)
    }

    /// The hashes of the bytes at `read_pos`: (2-byte, 3-byte, main).
    #[inline(always)]
    fn hashes(&self) -> (u32, u32, u32) {
        let t = crc32_table();
        let cur = &self.data[self.read_pos..];
        let temp = t[usize::from(cur[0])] ^ u32::from(cur[1]);
        let hash_2 = temp & HASH_2_MASK;
        let hash_3_full = temp ^ (u32::from(cur[2]) << 8);
        match self.kind {
            Kind::Hc3 => (hash_2, 0, hash_3_full & self.hash_mask),
            Kind::Hc4 | Kind::Bt4 => (
                hash_2,
                hash_3_full & HASH_3_MASK,
                (hash_3_full ^ (t[usize::from(cur[3])] << 5)) & self.hash_mask,
            ),
        }
    }

    /// Finds the matches at `read_pos` (lengths increasing) into `matches`, moves on, and
    /// returns the longest's length (extended past `nice_len` as liblzma's `lzma_mf_find`).
    pub(crate) fn find(&mut self, matches: &mut Vec<Match>) -> u32 {
        matches.clear();
        self.find_raw(matches);
        let mut len_best = 0;
        if let Some(last) = matches.last() {
            len_best = last.len;
            if len_best == self.nice_len {
                let limit = (self.avail() + 1).min(MATCH_LEN_MAX as usize) as u32;
                let p1 = self.read_pos - 1;
                let p2 = p1 - last.dist as usize - 1;
                len_best = self.common(p1, p2, len_best, limit);
            }
        }
        self.read_ahead += 1;
        len_best
    }

    /// Skips `amount` positions (inserting them into the tables).
    pub(crate) fn skip(&mut self, amount: u32) {
        if amount == 0 {
            return;
        }
        for _ in 0..amount {
            self.skip_one();
        }
        self.read_ahead += amount;
    }

    #[allow(clippy::disallowed_methods)] // one position's matches: at most `MATCH_LEN_MAX + 1` (its room)
    fn find_raw(&mut self, matches: &mut Vec<Match>) {
        let min = self.kind.hash_bytes();
        let len_limit = self.avail().min(self.nice_len as usize) as u32;
        if len_limit < min {
            // Near the end: liblzma moves on without inserting ("pending").
            self.read_pos += 1;
            return;
        }
        let pos = self.pos();
        let cur = self.read_pos;
        let (h2, h3, hv) = self.hashes();
        match self.kind {
            Kind::Hc3 => {
                let delta2 = pos.wrapping_sub(self.hash[h2 as usize]);
                let cur_match = self.hash[(FIX_3_HASH_SIZE + hv) as usize];
                self.hash[h2 as usize] = pos;
                self.hash[(FIX_3_HASH_SIZE + hv) as usize] = pos;
                let mut len_best = 2;
                if delta2 < self.cyclic_size && self.byte(cur - delta2 as usize) == self.byte(cur) {
                    len_best = self.common(cur - delta2 as usize, cur, len_best, len_limit);
                    matches.push(Match { len: len_best, dist: delta2 - 1 });
                    if len_best == len_limit {
                        self.son[self.cyclic_pos as usize] = cur_match;
                        self.move_pos();
                        return;
                    }
                }
                self.hc_find(len_limit, pos, cur_match, matches, len_best);
                self.move_pos();
            }
            Kind::Hc4 | Kind::Bt4 => {
                let mut delta2 = pos.wrapping_sub(self.hash[h2 as usize]);
                let delta3 = pos.wrapping_sub(self.hash[(FIX_3_HASH_SIZE + h3) as usize]);
                let cur_match = self.hash[(FIX_4_HASH_SIZE + hv) as usize];
                self.hash[h2 as usize] = pos;
                self.hash[(FIX_3_HASH_SIZE + h3) as usize] = pos;
                self.hash[(FIX_4_HASH_SIZE + hv) as usize] = pos;
                let mut len_best = 1;
                if delta2 < self.cyclic_size && self.byte(cur - delta2 as usize) == self.byte(cur) {
                    len_best = 2;
                    matches.push(Match { len: 2, dist: delta2 - 1 });
                }
                if delta2 != delta3 && delta3 < self.cyclic_size && self.byte(cur - delta3 as usize) == self.byte(cur) {
                    len_best = 3;
                    matches.push(Match { len: 0, dist: delta3 - 1 });
                    delta2 = delta3;
                }
                if let Some(last) = matches.last_mut() {
                    len_best = self.common(cur - delta2 as usize, cur, len_best, len_limit);
                    last.len = len_best;
                    if len_best == len_limit {
                        if self.kind == Kind::Bt4 {
                            self.bt_skip(len_limit, pos, cur_match);
                        } else {
                            self.son[self.cyclic_pos as usize] = cur_match;
                        }
                        self.move_pos();
                        return;
                    }
                }
                let len_best = len_best.max(3);
                if self.kind == Kind::Bt4 {
                    self.bt_find(len_limit, pos, cur_match, matches, len_best);
                } else {
                    self.hc_find(len_limit, pos, cur_match, matches, len_best);
                }
                self.move_pos();
            }
        }
    }

    fn skip_one(&mut self) {
        let min = self.kind.hash_bytes();
        let len_limit = self.avail().min(self.nice_len as usize) as u32;
        if len_limit < min {
            self.read_pos += 1;
            return;
        }
        let pos = self.pos();
        let (h2, h3, hv) = self.hashes();
        match self.kind {
            Kind::Hc3 => {
                let cur_match = self.hash[(FIX_3_HASH_SIZE + hv) as usize];
                self.hash[h2 as usize] = pos;
                self.hash[(FIX_3_HASH_SIZE + hv) as usize] = pos;
                self.son[self.cyclic_pos as usize] = cur_match;
            }
            Kind::Hc4 | Kind::Bt4 => {
                let cur_match = self.hash[(FIX_4_HASH_SIZE + hv) as usize];
                self.hash[h2 as usize] = pos;
                self.hash[(FIX_3_HASH_SIZE + h3) as usize] = pos;
                self.hash[(FIX_4_HASH_SIZE + hv) as usize] = pos;
                if self.kind == Kind::Bt4 {
                    self.bt_skip(len_limit, pos, cur_match);
                } else {
                    self.son[self.cyclic_pos as usize] = cur_match;
                }
            }
        }
        self.move_pos();
    }

    /// The slot of the position `delta` back in the cyclic buffer.
    #[inline(always)]
    fn back_slot(&self, delta: u32) -> usize {
        self.cyclic_pos.wrapping_sub(delta).wrapping_add(if delta > self.cyclic_pos { self.cyclic_size } else { 0 }) as usize
    }

    #[allow(clippy::disallowed_methods)] // one position's matches: at most `MATCH_LEN_MAX + 1` (its room)
    fn hc_find(&mut self, len_limit: u32, pos: u32, mut cur_match: u32, matches: &mut Vec<Match>, mut len_best: u32) {
        let cur = self.read_pos;
        self.son[self.cyclic_pos as usize] = cur_match;
        let mut depth = self.depth;
        loop {
            let delta = pos.wrapping_sub(cur_match);
            if depth == 0 || delta >= self.cyclic_size {
                return;
            }
            depth -= 1;
            let pb = cur - delta as usize;
            cur_match = self.son[self.back_slot(delta)];
            if self.byte(pb + len_best as usize) == self.byte(cur + len_best as usize) && self.byte(pb) == self.byte(cur) {
                let len = self.common(pb, cur, 1, len_limit);
                if len_best < len {
                    len_best = len;
                    matches.push(Match { len, dist: delta - 1 });
                    if len == len_limit {
                        return;
                    }
                }
            }
        }
    }

    #[allow(clippy::disallowed_methods)] // one position's matches: at most `MATCH_LEN_MAX + 1` (its room)
    fn bt_find(&mut self, len_limit: u32, pos: u32, mut cur_match: u32, matches: &mut Vec<Match>, mut len_best: u32) {
        let cur = self.read_pos;
        let mut ptr0 = (self.cyclic_pos as usize) * 2 + 1;
        let mut ptr1 = (self.cyclic_pos as usize) * 2;
        let (mut len0, mut len1) = (0u32, 0u32);
        let mut depth = self.depth;
        loop {
            let delta = pos.wrapping_sub(cur_match);
            if depth == 0 || delta >= self.cyclic_size {
                self.son[ptr0] = EMPTY;
                self.son[ptr1] = EMPTY;
                return;
            }
            depth -= 1;
            let pair = self.back_slot(delta) * 2;
            let pb = cur - delta as usize;
            let mut len = len0.min(len1);
            if self.byte(pb + len as usize) == self.byte(cur + len as usize) {
                len = self.common(pb, cur, len + 1, len_limit);
                if len_best < len {
                    len_best = len;
                    matches.push(Match { len, dist: delta - 1 });
                    if len == len_limit {
                        self.son[ptr1] = self.son[pair];
                        self.son[ptr0] = self.son[pair + 1];
                        return;
                    }
                }
            }
            if self.byte(pb + len as usize) < self.byte(cur + len as usize) {
                self.son[ptr1] = cur_match;
                ptr1 = pair + 1;
                cur_match = self.son[ptr1];
                len1 = len;
            } else {
                self.son[ptr0] = cur_match;
                ptr0 = pair;
                cur_match = self.son[ptr0];
                len0 = len;
            }
        }
    }

    fn bt_skip(&mut self, len_limit: u32, pos: u32, mut cur_match: u32) {
        let cur = self.read_pos;
        let mut ptr0 = (self.cyclic_pos as usize) * 2 + 1;
        let mut ptr1 = (self.cyclic_pos as usize) * 2;
        let (mut len0, mut len1) = (0u32, 0u32);
        let mut depth = self.depth;
        loop {
            let delta = pos.wrapping_sub(cur_match);
            if depth == 0 || delta >= self.cyclic_size {
                self.son[ptr0] = EMPTY;
                self.son[ptr1] = EMPTY;
                return;
            }
            depth -= 1;
            let pair = self.back_slot(delta) * 2;
            let pb = cur - delta as usize;
            let mut len = len0.min(len1);
            if self.byte(pb + len as usize) == self.byte(cur + len as usize) {
                len = self.common(pb, cur, len + 1, len_limit);
                if len == len_limit {
                    self.son[ptr1] = self.son[pair];
                    self.son[ptr0] = self.son[pair + 1];
                    return;
                }
            }
            if self.byte(pb + len as usize) < self.byte(cur + len as usize) {
                self.son[ptr1] = cur_match;
                ptr1 = pair + 1;
                cur_match = self.son[ptr1];
                len1 = len;
            } else {
                self.son[ptr0] = cur_match;
                ptr0 = pair;
                cur_match = self.son[ptr0];
                len0 = len;
            }
        }
    }
}

/// Tests: the table entries a block's setup writes on this thread (match finder tables made or
/// cleared, parser steps reset, length prices computed or copied), to bound the setup of a block
/// by its length.
#[cfg(test)]
pub(crate) mod setup {
    use core::cell::Cell;

    std::thread_local! {
        static WRITTEN: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn add(entries: usize) {
        WRITTEN.with(|w| w.set(w.get().saturating_add(entries)));
    }

    /// The entries written on this thread since the last call.
    pub(crate) fn take() -> usize {
        WRITTEN.with(|w| w.replace(0))
    }
}
