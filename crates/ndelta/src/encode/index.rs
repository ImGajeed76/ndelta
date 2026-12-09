//! The hash indexes of the base and the new data: keys hashed into slots with tags, buckets of
//! several ways, filled by several threads for large data ([`Index`]).

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// The bucket of the `LEN` bytes at `pos`: up to 8 bytes hashed directly, longer keys (up to 16)
/// folded from two words.
#[inline]
fn slot_hash<const LEN: usize>(data: &[u8], pos: usize, bits: u32) -> usize {
    if LEN <= 8 {
        hash(read_u64(data, pos), LEN, bits)
    } else {
        let tail = read_u64(data, pos + LEN - 8).rotate_left(23);
        hash(
            read_u64(data, pos) ^ tail.wrapping_mul(0xFF51_AFD7_ED55_8CCD),
            8,
            bits,
        )
    }
}

/// Hash values are below `1 << bits`, at most 28 bits, so the casts cannot truncate.
#[allow(clippy::cast_possible_truncation)]
fn hash(word: u64, len: usize, bits: u32) -> usize {
    (product(word, len) >> (64 - bits)) as usize
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn product(word: u64, len: usize) -> u64 {
    (word << (64 - 8 * len as u32)).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// [`slot_hash`] and 32 more bits of the same product, whose top ones tag a slot
/// ([`Index::tag_mask`]): the bits just below the bucket, but no higher than those that
/// depend on the first `MIN` bytes alone. The key's bytes enter the product from bit
/// `64 - 8 * LEN` up, and the bits of a product below some bit depend only on the factors'
/// bits below it: keys that start with the same `MIN` bytes have the same tag, so a candidate
/// with another tag matches fewer than `MIN` bytes.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn slot_hash_tag<const LEN: usize, const MIN: usize>(data: &[u8], pos: usize, bits: u32) -> (usize, u32) {
    if LEN <= 8 {
        split_product::<LEN, MIN>(product(read_u64(data, pos), LEN), bits)
    } else {
        // Longer keys are folded from two words: their tag is the product of the first `MIN`
        // bytes alone.
        (slot_hash::<LEN>(data, pos, bits), (product(read_u64(data, pos), MIN) >> 32) as u32)
    }
}

/// The bucket and the tag bits ([`slot_hash_tag`]) of a key's hash product (keys of up to
/// eight bytes: [`Index::with_tags`] checks).
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn split_product<const LEN: usize, const MIN: usize>(product: u64, bits: u32) -> (usize, u32) {
    let below = 64u32.saturating_sub(8 * LEN.saturating_sub(MIN) as u32).min(64 - bits);
    ((product >> (64 - bits)) as usize, (product << (64 - below) >> 32) as u32)
}

/// Tags take at most this many of a slot's high bits.
const TAG_BITS: u32 = 8;

/// Index tables hold at most `1 << MAX_SLOTS_LOG2` positions (256 MiB at 4 bytes each); larger
/// inputs overwrite older entries instead of growing memory further.
pub(crate) const MAX_SLOTS_LOG2: u32 = 26;
/// [`Config::limited`] at the defaults.
pub(super) const DEFAULT_LIMITED: u64 = Config::limited_of(MAX_SLOTS_LOG2, [mib(ONE_STREAM_MAX), mib(SELF_STREAM_MAX), mib(RANDOM_PARSED_MAX)]);

/// Indexes of at least this many positions are filled by several threads. Below, one
/// thread was faster: the positions handed over between threads fill buffers as large as the
/// index, paged in anew for every encode (data, 3 MB: 12 ms on 3 threads, 7 ms on one).
const PARALLEL_INDEX_MIN: usize = 1 << 25;

/// Positions an index takes in one round of [`Index::fill`] (8 bytes each while buffered).
const FILL_ROUND: usize = 1 << 24;

/// Positions a thread of a parallel [`Index::fill`] round hashes at least: hashing one takes a
/// few nanoseconds, starting a thread and its share's buffers tens of microseconds. Bounds the
/// threads of a round by its positions, whatever count was asked for (a full round: 256).
const FILL_SHARE_MIN: usize = 1 << 16;

/// The positions one thread of [`Index::fill`] hashed in a round, by the range of buckets they
/// go to: (bucket within the range, value).
type Sorted = Vec<Vec<Vec<(u32, u32)>>>;


/// Positions are stored as `u32`, up to this many; longer data is indexed at multiples of a
/// power of two ([`index_shift`]).
pub(super) const MAX_INDEXED: usize = u32::MAX as usize - 1;

/// The power of two that positions of data `len` bytes long are divided by in an index: 0 up
/// to `MAX_INDEXED` bytes. Before, an index reached only the first 4 GiB: zips of 20 GB that
/// differ in one file came to a 1.99 GB delta (xdelta3: 8.5 MB), the rest found only by reps.
/// Such data is indexed every few hundred bytes anyway, so rounding the positions down costs
/// nothing.
const fn index_shift(len: usize) -> u32 {
    let mut shift = 0;
    while len >> shift >= MAX_INDEXED {
        shift += 1;
    }
    shift
}

/// The greedy parser's choice among the candidates offered at one position `i`.
/// `RAW`: copies are priced in level 0's raw operations.
pub(super) struct Pick<'s, const RAW: bool> {
    pub(super) base: &'s [u8],
    pub(super) new: &'s [u8],
    pub(super) i: usize,
    /// The first eight bytes at `i`, and how many bytes a match may count.
    pub(super) here: u64,
    pub(super) limit: usize,
    /// Literals before `i` that a base match may extend back over.
    pub(super) room: usize,
    pub(super) st: &'s State,
    pub(super) anchor: Option<usize>,
    /// [`Parser::returns`].
    pub(super) returns: (u32, u32),
    /// What covering each of the `skipped` positions before `i` adds to a score, for the lazy
    /// step's look-ahead: a copy there extended back over them leaves none of them a literal.
    pub(super) ease: i64,
    pub(super) skipped: usize,
    /// The best score so far (before the first, the least that counts) and its candidate
    /// (length 0: none).
    pub(super) score: i64,
    pub(super) best: Cand,
    /// The longest match offered, usable or not.
    pub(super) longest: usize,
}

impl<const RAW: bool> Pick<'_, RAW> {
    #[inline(always)]
    pub(super) fn offer(&mut self, src: Src, len: usize, back: usize) {
        self.offer_as(src, len, back, false);
    }

    /// [`Pick::offer`], for a copy that costs a repeat's symbol if `repeat`.
    #[inline(always)]
    fn offer_as(&mut self, src: Src, len: usize, back: usize, repeat: bool) {
        self.longest = self.longest.max(len);
        if len < Parser::min_len(src) {
            return;
        }
        if RAW {
            self.offer_raw(src, len, back);
            return;
        }
        let len_bits = 2 * i64::from(usize::BITS - len.leading_zeros());
        #[allow(clippy::cast_possible_wrap)]
        let gain = len as i64 * 8 + self.covered(back);
        // No source costs less than the cursor's three bits.
        if gain - len_bits - 3 < self.score {
            return;
        }
        let st = self.st;
        let named = st.canonical(src);
        // Leaving the anchored alignment for a far source costs coming back too.
        let leave = match named {
            Src::Base(p) if self.anchor.is_some_and(|a| p.abs_diff(a) > ANCHOR_NEAR) => {
                Parser::source_bits(st, named)
            }
            _ => 0,
        };
        let source = Parser::source_bits(st, if repeat { Src::Rep(1) } else { named });
        let score = gain - source - len_bits - leave;
        if score >= self.score {
            self.score = score;
            self.best = Cand { src, len, back };
        }
    }

    /// [`Pick::offer`] priced in level 0's raw operations, which name a source by its offset
    /// from the cursor (no repeats) in whole bytes: the operation (its length, and its offset or
    /// distance), the header of the literal run it splits, and for a base copy far from the
    /// anchored alignment, its offset again to come back (repeats too: raw names none) times the
    /// share of the parse's detours that came back ([`Parser::returns`]).
    #[inline(always)]
    fn offer_raw(&mut self, src: Src, len: usize, back: usize) {
        #[allow(clippy::cast_possible_wrap)]
        let gain = len as i64 * 8 + self.covered(back);
        #[allow(clippy::cast_possible_wrap)]
        let head = 8 * (crate::raw::op_len(len) + 1) as i64;
        if gain - head < self.score {
            return;
        }
        let st = self.st;
        let bits = match (st.base_offset(src), src) {
            (Some(from), _) => {
                let own = crate::raw::offset_len(from, st.last_end());
                let far = self.anchor.is_some_and(|a| from.abs_diff(a) > ANCHOR_NEAR);
                let (back, seen) = if far { self.returns } else { (0, 1) };
                8 * own as u64 * u64::from(seen + back) / u64::from(seen)
            }
            (None, Src::Target(dist)) => 8 * crate::raw::varint_len(dist as u64) as u64,
            (None, _) => 0,
        };
        #[allow(clippy::cast_possible_wrap)]
        let score = gain - head - bits as i64;
        if score >= self.score {
            self.score = score;
            self.best = Cand { src, len, back };
        }
    }

    /// What covering `back` positions before `i` adds to a score ([`Pick::ease`]).
    #[inline(always)]
    #[allow(clippy::cast_possible_wrap)]
    fn covered(&self, back: usize) -> i64 {
        self.ease * back.min(self.skipped) as i64
    }

    /// Offers the base at `p`, if it is no repeat, extended back over the literals before.
    #[inline(always)]
    pub(super) fn base_at(&mut self, p: usize) {
        if p < self.base.len() && !self.st.reps.contains(&p) {
            let len = word_match(self.base, p, self.new, self.i, self.here, self.limit);
            if len >= MIN_BASE_COPY {
                let k = p.min(self.room);
                let back = common_suffix(&self.base[p - k..p], &self.new[self.i - k..self.i]);
                self.offer(Src::Base(p - back), len + back, back);
            }
        }
    }

    /// As [`Pick::base_at`], without extending back or scoring a candidate that could not
    /// beat the best so far even with every literal before it: the same pick, for the index
    /// buckets, after which `longest` is not read.
    #[inline(always)]
    pub(super) fn base_candidate(&mut self, p: usize) {
        if p < self.base.len() {
            let len = word_match(self.base, p, self.new, self.i, self.here, self.limit);
            if len >= MIN_BASE_COPY && !self.st.reps.contains(&p) {
                let k = p.min(self.room);
                #[allow(clippy::cast_possible_wrap)]
                let most = (len + k) as i64 * 8 - 2 * i64::from(usize::BITS - len.leading_zeros()) - 3;
                if most < self.score {
                    return;
                }
                let back = common_suffix(&self.base[p - k..p], &self.new[self.i - k..self.i]);
                self.offer(Src::Base(p - back), len + back, back);
            }
        }
    }

    /// Offers the output `dist` bytes back, the last target distance, if it matches at least
    /// `min` bytes: from [`REPEAT_TARGET_MIN`] bytes priced as a repeat, the symbol the fast
    /// layouts name it with (shorter lengths are escaped there).
    #[inline(always)]
    pub(super) fn target_at(&mut self, dist: usize, min: usize) {
        let len = word_match(
            self.new,
            self.i - dist,
            self.new,
            self.i,
            self.here,
            self.limit,
        );
        if len >= min {
            self.offer_as(Src::Target(dist), len, 0, len >= REPEAT_TARGET_MIN);
        }
    }

    /// The target index's candidate at `p`, extended back over the literals before (the
    /// distance stays) as base candidates are, without scoring one that could not beat the
    /// best so far even with every literal before it. The greedy parse finds repeats of new
    /// text late where a common bucket evicted the start or the search skips positions (levels
    /// 0 and 1 on fair12-14 tuning text, median per file -0.3% to -1.1% and totals -3.6% to
    /// -4.4% at level 0, -0.2% to -0.8% and -2.0% to -2.3% at level 1, p90 1.0000; executables
    /// -0.5% / -0.8%; encode instructions +6.4% / +3.1%, decode -1% / -1.9%).
    #[inline(always)]
    pub(super) fn target_candidate(&mut self, p: usize) {
        let len = word_match(self.new, p, self.new, self.i, self.here, self.limit);
        if len < MIN_TARGET_COPY {
            return;
        }
        let k = p.min(self.room);
        #[allow(clippy::cast_possible_wrap)]
        let most = (len + k) as i64 * 8 - 2 * i64::from(usize::BITS - len.leading_zeros()) - 3;
        if most < self.score {
            return;
        }
        let back = common_suffix(&self.new[p - k..p], &self.new[self.i - k..self.i]);
        self.offer(Src::Target(self.i - p), len + back, back);
    }
}

/// How far `src[p..]` matches `new[i..]`, whose first eight bytes are `here`, up to `limit`
/// bytes.
#[inline(always)]
pub(super) fn word_match(src: &[u8], p: usize, new: &[u8], i: usize, here: u64, limit: usize) -> usize {
    let same = (read_u64(src, p) ^ here).trailing_zeros() as usize / 8;
    let len = if same == 8 && limit > 8 {
        8 + match_len(&src[(p + 8).min(src.len())..], &new[i + 8..i + limit])
    } else {
        same
    };
    len.min(limit).min(src.len() - p)
}

/// Hash of the next `LEN` bytes to the last `WAYS` positions seen with it.
///
/// A slot holds a position plus `floor + 1`; values up to `floor` are empty. A reused table
/// starts with its floor above every value it held, so it needs no clearing: for a small edit
/// in a large file, clearing took longer than the rest of the encode. Data longer than
/// `MAX_INDEXED` holds positions divided by `1 << shift`, inserted at multiples of it.
///
/// With `TAG_MIN` above 0 the slots' free high bits hold tags ([`Index::tag_mask`]) that rule
/// out candidates matching fewer than `TAG_MIN` bytes ([`slot_hash_tag`]).
pub(super) struct Index<const LEN: usize, const TAG_MIN: usize = 0> {
    pub(super) slots: Vec<u32>,
    bits: u32,
    ways: usize,
    pub(super) floor: u32,
    shift: u32,
    /// Positions below this are not offered (a stream's sliding base window has left them).
    low: usize,
    /// Bound on the values this table may hold: `floor` plus the data length plus one.
    top: u32,
    /// The high bits of each slot that hold a tag of its bytes' hash rather than the value
    /// (0: none; at most `TAG_BITS`, as many as the data's length leaves free, so that the
    /// same length always has the same tags; a reused table goes on above the values it held
    /// while they fit below the tags, and is cleared otherwise): [`Index::bucket_tagged`]
    /// passes over the candidates whose tag differs, which cannot match, without reading them
    /// (in a large base each such read was a cache miss, and most searches of binary data match
    /// none). Each bit counts: two bits fewer above 4 M positions made level 1 3.5% slower on
    /// executables.
    pub(super) tag_mask: u32,
    /// Whether the parse fills it only where it goes ([`Index::new`]).
    sparse: bool,
}

impl<const LEN: usize, const TAG_MIN: usize> Drop for Index<LEN, TAG_MIN> {
    fn drop(&mut self) {
        // A large table the parse fills only where it goes is not kept: the next one is taken
        // zeroed and faults in only the pages it uses, where this one's pages, touched segment
        // after segment, stayed with the thread (8 stream workers each held up to 192 MiB).
        if self.slots.capacity() <= spare_max_slots() && !(self.sparse && self.slots.capacity() > SPARE_MAX_SLOTS) {
            let table = (core::mem::take(&mut self.slots), self.top, self.tag_mask);
            with_spare(|spare| {
                if spare.len() < SPARE_TABLES {
                    #[allow(clippy::disallowed_methods)] // at most `SPARE_TABLES`
                    spare.push(table);
                } else if let Some(k) = (0..spare.len()).min_by_key(|&k| spare[k].0.capacity())
                    && spare[k].0.capacity() < table.0.capacity()
                {
                    spare[k] = table;
                }
            });
        }
    }
}

impl<const LEN: usize, const TAG_MIN: usize> Index<LEN, TAG_MIN> {
    const TAGS: bool = TAG_MIN > 0;

    /// An empty index for `span` positions of data `len` bytes long, which the parse fills
    /// only where it goes (a target index).
    pub(super) fn new(span: usize, ways: usize, len: usize, max_log2: u32) -> Self {
        Self::made(span, ways, len, false, true, max_log2)
    }

    /// [`Index::new`], filled whole, with tags if `tags` and the type keeps them.
    pub(super) fn with_tags(span: usize, ways: usize, len: usize, tags: bool, max_log2: u32) -> Self {
        Self::made(span, ways, len, tags, false, max_log2)
    }

    /// [`Index::new`] (`sparse`) or [`Index::with_tags`].
    #[allow(clippy::disallowed_methods)] // 2^bits slots, bits within the index-bits limit (at most 26 on 32-bit targets: 256 MiB)
    fn made(span: usize, ways: usize, len: usize, tags: bool, sparse: bool, max_log2: u32) -> Self {
        const { assert!(TAG_MIN <= LEN && TAG_MIN <= 8) };
        // At most `2^max_log2` positions ([`crate::Limits::index_bits`]); research
        // (`NDT_SLOTSLOG2`, 8-30): another largest size; at least 256 slots a way.
        let slots_log2 = crate::tune::get("SLOTSLOG2", max_log2 as usize).clamp(8, 30);
        let cap = u32::try_from(slots_log2).unwrap_or(max_log2).saturating_sub(ways.next_power_of_two().ilog2()).max(8);
        let bits = (usize::BITS - span.max(1).leading_zeros()).clamp(8, cap + 1) - 1;
        let size = ways << bits;
        let (mut slots, used, used_mask) = with_spare(|spare| {
            // The smallest table that is large enough, else the largest.
            let fits = (0..spare.len())
                .filter(|&k| spare[k].0.capacity() >= size)
                .min_by_key(|&k| spare[k].0.capacity());
            let pick = fits.or_else(|| (0..spare.len()).max_by_key(|&k| spare[k].0.capacity()));
            pick.map(|k| spare.swap_remove(k)).unwrap_or_default()
        });
        let shift = index_shift(len);
        let indexed = (len >> shift).min(MAX_INDEXED);
        #[allow(clippy::cast_possible_truncation)]
        let tag_mask = if Self::TAGS && tags {
            let free = (indexed as u32 + 1).leading_zeros().min(TAG_BITS);
            !(u32::MAX >> free)
        } else {
            0
        };
        // A reused table's values are at most `used` only under tags as wide as its own (else
        // its tags read as values). In 64 bits: on 32-bit targets the sum may not fit `usize`
        // either.
        let fits = used_mask == tag_mask && u64::from(used) + (indexed as u64) < u64::from(!tag_mask);
        let floor = if fits && slots.capacity() >= size {
            slots.truncate(size);
            slots.resize(size, 0);
            used
        } else if sparse && slots.capacity() == 0 && size > SPARE_MAX_SLOTS {
            // A large table the parse fills only where it goes, with no spare to clear, is
            // taken zeroed from the allocator, not written with zeros: freshly mapped, its pages
            // fault in only where positions go in (a stream segment like its base: at the ends
            // of its long copies; 8 threads streaming a 357 MB zip held 1,638 MiB, not 2,860).
            // Not a table filled whole: each page it reads before writing faulted twice (the
            // zero page, then its own), 46% more faults for a base index. A spare too small is
            // still grown, its pages kept.
            slots = vec![0; size];
            0
        } else {
            slots.clear();
            slots.resize(size, 0);
            0
        };
        #[allow(clippy::cast_possible_truncation)]
        let top = floor + indexed as u32 + 1;
        Self {
            slots,
            bits,
            ways,
            floor,
            shift,
            low: 0,
            top,
            tag_mask,
            sparse,
        }
    }

    /// Whether the slots hold tags.
    #[inline(always)]
    pub(super) fn tagged(&self) -> bool {
        Self::TAGS && self.tag_mask != 0
    }

    /// The bucket of the `LEN` bytes at `pos` and their tag in a table of `1 << bits`
    /// buckets with tags `tag_mask`.
    #[inline(always)]
    fn hash_tag<const TAGGED: bool>(data: &[u8], pos: usize, bits: u32, tag_mask: u32) -> (usize, u32) {
        if Self::TAGS && TAGGED {
            let (h, tag) = slot_hash_tag::<LEN, TAG_MIN>(data, pos, bits);
            (h, tag & tag_mask)
        } else {
            (slot_hash::<LEN>(data, pos, bits), 0)
        }
    }

    /// The mask of a slot's value.
    #[inline(always)]
    pub(super) fn value_mask(&self) -> u32 {
        if Self::TAGS { !self.tag_mask } else { u32::MAX }
    }

    /// Stops offering positions below `low`.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(super) fn set_low(&mut self, low: usize) {
        self.low = low;
    }

    /// The slot value of `pos` (a multiple of `1 << shift`).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn value(floor: u32, shift: u32, pos: usize) -> u32 {
        (pos >> shift) as u32 + floor + 1
    }

    #[inline]
    pub(super) fn insert(&mut self, data: &[u8], pos: usize) {
        let pos = pos >> self.shift << self.shift;
        if pos + LEN <= data.len() && pos >> self.shift < MAX_INDEXED {
            let (h, tag) = if self.tagged() {
                Self::hash_tag::<true>(data, pos, self.bits, self.tag_mask)
            } else {
                Self::hash_tag::<false>(data, pos, self.bits, 0)
            };
            let at = h * self.ways;
            push_front(&mut self.slots[at..at + self.ways], Self::value(self.floor, self.shift, pos) | tag);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert` would (at most `NEAR_BATCH` of them), asking for all
    /// their buckets first: a parser's dense index is larger than the cache.
    #[inline]
    pub(super) fn insert_block(&mut self, data: &[u8], range: (usize, usize), dense: usize, far: usize) {
        if self.tagged() {
            self.insert_block_with::<true>(data, range, dense, far);
        } else {
            self.insert_block_with::<false>(data, range, dense, far);
        }
    }

    /// [`Index::insert_block`], with tags or without.
    #[inline]
    fn insert_block_with<const TAGGED: bool>(
        &mut self,
        data: &[u8],
        (start, end): (usize, usize),
        dense: usize,
        far: usize,
    ) {
        let mut batch = [(0u32, 0u32); NEAR_BATCH];
        let mut n = 0;
        let stop = end
            .min((data.len() + 1).saturating_sub(LEN))
            .min(MAX_INDEXED.saturating_mul(1 << self.shift));
        let mut pos = start.next_multiple_of(dense);
        // `pos % far`, kept up to date without dividing.
        let mut rem = pos % far;
        while pos < stop && n < NEAR_BATCH {
            if rem != 0 {
                let at = pos >> self.shift << self.shift;
                let (h, tag) = Self::hash_tag::<TAGGED>(data, at, self.bits, self.tag_mask);
                prefetch(&self.slots, h * self.ways);
                let value = Self::value(self.floor, self.shift, at) | tag;
                #[allow(clippy::cast_possible_truncation)]
                {
                    batch[n] = (h as u32, value);
                }
                n += 1;
            }
            pos += dense;
            rem += dense;
            while rem >= far {
                rem -= far;
            }
        }
        for &(h, value) in &batch[..n] {
            let at = h as usize * self.ways;
            push_front(&mut self.slots[at..at + self.ways], value);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert` would, into a table of buckets of 4 slots without a
    /// shift: those whose hashed bytes lie inside the data in one loop
    /// ([`Index::insert_spaced_inside`]), the few others one at a time. Returns whether it did.
    pub(super) fn insert_spaced(&mut self, data: &[u8], (start, end): (usize, usize), dense: usize, far: usize) -> bool {
        if self.shift != 0 || self.ways != 4 {
            return false;
        }
        let stop = end.min((data.len() + 1).saturating_sub(LEN.max(8))).min(MAX_INDEXED);
        let keys = (self.bits, self.tag_mask, self.floor);
        let range = (start, stop);
        match (self.tagged(), self.slots.len() >= PREFETCH_MIN_SLOTS) {
            (true, true) => Self::insert_spaced_inside::<true, 4, true>(&mut self.slots, data, range, dense, far, keys),
            (true, false) => Self::insert_spaced_inside::<true, 4, false>(&mut self.slots, data, range, dense, far, keys),
            (false, true) => Self::insert_spaced_inside::<false, 4, true>(&mut self.slots, data, range, dense, far, keys),
            (false, false) => Self::insert_spaced_inside::<false, 4, false>(&mut self.slots, data, range, dense, far, keys),
        }
        let mut pos = start.max(stop).next_multiple_of(dense);
        while pos < end {
            if pos % far != 0 {
                self.insert(data, pos);
            }
            pos += dense;
        }
        true
    }

    /// [`Index::insert_spaced`] of the positions below `stop`, whose hashed bytes lie inside
    /// `data`, into buckets of `WAYS` slots (`keys`: bits, tag mask, floor). With `AHEAD`, the
    /// buckets of `NEAR_BATCH` positions are asked for before any of them is written (tables
    /// larger than the cache).
    #[inline(never)]
    fn insert_spaced_inside<const TAGGED: bool, const WAYS: usize, const AHEAD: bool>(
        slots: &mut [u32],
        data: &[u8],
        (start, stop): (usize, usize),
        dense: usize,
        far: usize,
        (bits, tag_mask, floor): (u32, u32, u32),
    ) {
        let key = LEN.max(8);
        let (buckets, _) = slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let push = |bucket: &mut [u32; WAYS], value: u32| {
            bucket.copy_within(..WAYS - 1, 1);
            bucket[0] = value;
        };
        let mut batch = [(0, 0); NEAR_BATCH];
        let mut n = 0;
        let mut pos = start.next_multiple_of(dense);
        // The first multiple of `far` from `pos` on.
        let mut next_far = pos.div_ceil(far).saturating_mul(far);
        while pos < stop {
            let run = next_far.min(stop);
            while pos < run {
                let (h, tag) = Self::hash_tag::<TAGGED>(&data[pos..pos + key], 0, bits, tag_mask);
                let value = Self::value(floor, 0, pos) | tag;
                if AHEAD {
                    prefetch(buckets, h & mask);
                    batch[n % NEAR_BATCH] = (h & mask, value);
                    n += 1;
                    if n == NEAR_BATCH {
                        for &(h, value) in &batch {
                            push(&mut buckets[h & mask], value);
                        }
                        n = 0;
                    }
                } else {
                    push(&mut buckets[h & mask], value);
                }
                pos += dense;
            }
            if pos == next_far {
                pos += dense;
            }
            while next_far < pos {
                next_far = next_far.saturating_add(far);
            }
        }
        for &(h, value) in &batch[..n] {
            push(&mut buckets[h & mask], value);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert_block` would, if the table is small enough to stay in
    /// cache and holds every position: one loop with neither prefetches nor a batch. Returns
    /// whether it did.
    #[inline(always)]
    pub(super) fn insert_direct(&mut self, data: &[u8], range: (usize, usize), dense: usize, far: usize) -> bool {
        if self.shift != 0 || self.slots.len() >= PREFETCH_MIN_SLOTS {
            return false;
        }
        match (self.tagged(), self.ways) {
            (true, 4) => self.insert_direct_with::<true, 4>(data, range, dense, far),
            (false, 1) => self.insert_direct_with::<false, 1>(data, range, dense, far),
            (false, 2) => self.insert_direct_with::<false, 2>(data, range, dense, far),
            (false, 4) => self.insert_direct_with::<false, 4>(data, range, dense, far),
            _ => return false,
        }
        true
    }

    /// [`Index::insert_direct`] into buckets of `WAYS` slots, with tags or without.
    #[inline]
    fn insert_direct_with<const TAGGED: bool, const WAYS: usize>(
        &mut self,
        data: &[u8],
        (start, end): (usize, usize),
        dense: usize,
        far: usize,
    ) {
        let (bits, tag_mask, floor) = (self.bits, self.tag_mask, self.floor);
        let (buckets, _) = self.slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let stop = end.min((data.len() + 1).saturating_sub(LEN)).min(MAX_INDEXED);
        let mut pos = start.next_multiple_of(dense);
        // The first multiple of `far` from `pos` on.
        let mut next_far = pos.div_ceil(far).saturating_mul(far);
        while pos < stop {
            let run = next_far.min(stop);
            while pos < run {
                let (h, tag) = Self::hash_tag::<TAGGED>(data, pos, bits, tag_mask);
                let bucket = &mut buckets[h & mask];
                bucket.copy_within(..WAYS - 1, 1);
                bucket[0] = Self::value(floor, 0, pos) | tag;
                pos += dense;
            }
            if pos == next_far {
                pos += dense;
            }
            while next_far < pos {
                next_far = next_far.saturating_add(far);
            }
        }
    }

    /// Inserts every position of `runs` in order, as repeated `insert` calls would, at most
    /// `FILL_ROUND` positions at a time: the positions handed between threads are buffered,
    /// and over a 20 GB base the long index's took 20 GB. The buffers are kept from one round
    /// to the next.
    pub(super) fn fill(&mut self, data: &[u8], runs: &[Run], threads: usize) {
        let total: usize = runs.iter().map(|r| r.2).sum();
        let threads = if total >= PARALLEL_INDEX_MIN { threads } else { 1 };
        let mut buffers = Vec::new();
        let mut round: Vec<Run> = Vec::new();
        let mut room = FILL_ROUND;
        for &(mut start, step, mut count) in runs {
            while count > 0 {
                let take = count.min(room);
                #[allow(clippy::disallowed_methods)] // a few runs a round
                round.push((start, step, take));
                start += take * step;
                count -= take;
                room -= take;
                if room == 0 {
                    self.fill_round(data, &round, threads, &mut buffers);
                    round.clear();
                    room = FILL_ROUND;
                }
            }
        }
        if !round.is_empty() {
            self.fill_round(data, &round, threads, &mut buffers);
        }
    }

    /// [`Index::fill`] in one go. With several threads, each hashes a share of the
    /// positions, sorted out by the range of buckets they fall in (into `buffers`, one set a
    /// thread), and each range is then filled by one thread.
    fn fill_round(&mut self, data: &[u8], runs: &[Run], threads: usize, buffers: &mut Sorted) {
        if self.tagged() {
            self.fill_round_with::<true>(data, runs, threads, buffers);
        } else {
            self.fill_round_with::<false>(data, runs, threads, buffers);
        }
    }

    /// [`Index::fill_round`], with tags or without.
    fn fill_round_with<const TAGGED: bool>(&mut self, data: &[u8], runs: &[Run], threads: usize, buffers: &mut Sorted) {
        let total: usize = runs.iter().map(|r| r.2).sum();
        let threads = crate::sync::threads_for(threads, total, FILL_SHARE_MIN);
        let parts = threads.next_power_of_two().min(1 << self.bits);
        let (ways, bits, floor, shift) = (self.ways, self.bits, self.floor, self.shift);
        let tag_mask = self.tag_mask;
        let hashed = move |pos: usize| {
            let pos = pos >> shift << shift;
            (pos + LEN <= data.len() && pos >> shift < MAX_INDEXED).then(|| {
                let (h, tag) = Self::hash_tag::<TAGGED>(data, pos, bits, tag_mask);
                (h, Self::value(floor, shift, pos) | tag)
            })
        };
        if parts <= 1 && shift == 0 {
            // Positions whose hashed bytes lie inside the data first, read without the
            // checks for the end; then the rest.
            for &(start, step, count) in runs {
                let body = Self::inside(data, (start, step, count));
                let ahead = self.slots.len() >= PREFETCH_MIN_SLOTS;
                let keys = (bits, tag_mask, floor);
                if !Self::fill_inside_with::<TAGGED>(&mut self.slots, ways, data, (start, step, body), keys, ahead) {
                    let body_run = (0..body).map(|k| start + k * step);
                    fill_slots(&mut self.slots, ways, body_run.filter_map(hashed));
                }
                let run = (body..count).map(|k| start + k * step);
                fill_slots(&mut self.slots, ways, run.filter_map(hashed));
            }
            return;
        }
        let shift = bits - parts.ilog2();
        let share = total.div_ceil(threads);
        let held: Vec<_> = core::mem::take(buffers).into_iter().map(crate::sync::Lock::new).collect();
        #[allow(clippy::cast_possible_truncation)]
        let sorted: Sorted = crate::parallel(threads, threads, |t| {
            let mut out = held.get(t).map(|h| core::mem::take(&mut *h.lock())).unwrap_or_default();
            #[allow(clippy::disallowed_methods)] // `parts`: the threads, a power of two at most
            out.resize_with(parts, Vec::new);
            for part in &mut out {
                part.clear();
                #[allow(clippy::disallowed_methods)] // a round's positions: at most `FILL_ROUND` in all
                part.reserve(share / parts + 64);
            }
            let (mut skip, mut left) = (t * share, share);
            for &(start, step, count) in runs {
                let from = skip.min(count);
                let to = count.min(from + left);
                skip -= from;
                left -= to - from;
                for (h, value) in (from..to).filter_map(|k| hashed(start + k * step)) {
                    #[allow(clippy::disallowed_methods)] // a round's positions: at most `FILL_ROUND` in all
                    out[h >> shift].push(((h & ((1 << shift) - 1)) as u32, value));
                }
            }
            out
        });
        let by_thread = &sorted;
        let jobs: Vec<_> = self
            .slots
            .chunks_mut(ways << shift)
            .enumerate()
            .map(|(part, slots)| {
                let mine = by_thread
                    .iter()
                    .flat_map(move |by_part| by_part[part].iter())
                    .map(|&(h, value)| (h as usize, value));
                move || fill_slots(slots, ways, mine)
            })
            .collect();
        crate::sync::run_all(jobs);
        *buffers = sorted;
    }

    /// How many of the first positions of `run` have all their hashed bytes inside `data`
    /// (and are below `MAX_INDEXED`).
    fn inside(data: &[u8], (start, step, count): Run) -> usize {
        match data.len().checked_sub(LEN.max(8)) {
            Some(last) if start <= last.min(MAX_INDEXED - 1) => ((last.min(MAX_INDEXED - 1) - start) / step + 1).min(count),
            _ => 0,
        }
    }

    /// [`Index::fill_inside`] for buckets of `ways` slots, `false` for widths it lacks.
    fn fill_inside_with<const TAGGED: bool>(
        slots: &mut [u32],
        ways: usize,
        data: &[u8],
        run: Run,
        keys: (u32, u32, u32),
        ahead: bool,
    ) -> bool {
        match (ways, ahead) {
            (1, false) => Self::fill_inside::<TAGGED, 1, false>(slots, data, run, keys),
            (1, true) => Self::fill_inside::<TAGGED, 1, true>(slots, data, run, keys),
            (2, false) => Self::fill_inside::<TAGGED, 2, false>(slots, data, run, keys),
            (2, true) => Self::fill_inside::<TAGGED, 2, true>(slots, data, run, keys),
            (4, false) => Self::fill_inside::<TAGGED, 4, false>(slots, data, run, keys),
            (4, true) => Self::fill_inside::<TAGGED, 4, true>(slots, data, run, keys),
            (8, false) => Self::fill_inside::<TAGGED, 8, false>(slots, data, run, keys),
            (8, true) => Self::fill_inside::<TAGGED, 8, true>(slots, data, run, keys),
            _ => return false,
        }
        true
    }

    /// Puts each position of `run` first in its bucket of `WAYS` slots, in order, as
    /// [`fill_slots`] does, in a table of `1 << bits` buckets (`keys`: bits, tag mask, floor)
    /// without a shift, where every position's hashed bytes lie inside `data`
    /// ([`Index::inside`]): one loop that reads each key without checking for the end. With
    /// `AHEAD`, the buckets of `FILL_AHEAD` positions are asked for before any of them is
    /// written (tables larger than the cache).
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)]
    fn fill_inside<const TAGGED: bool, const WAYS: usize, const AHEAD: bool>(
        slots: &mut [u32],
        data: &[u8],
        (start, step, count): Run,
        (bits, tag_mask, floor): (u32, u32, u32),
    ) {
        if count == 0 {
            return;
        }
        let key = LEN.max(8);
        let window = &data[start..start + (count - 1) * step + key];
        let (buckets, _) = slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let push = |bucket: &mut [u32; WAYS], value: u32| {
            bucket.copy_within(..WAYS - 1, 1);
            bucket[0] = value;
        };
        // Positions are below `MAX_INDEXED`: `at` fits.
        let first = Self::value(floor, 0, start);
        let mut at = 0;
        if !AHEAD {
            while let Some(bytes) = window.get(at..at + key) {
                let (h, tag) = Self::hash_tag::<TAGGED>(bytes, 0, bits, tag_mask);
                push(&mut buckets[h & mask], (first + at as u32) | tag);
                at += step;
            }
            return;
        }
        let mut batch = [(0, 0); FILL_AHEAD];
        loop {
            let mut n = 0;
            while n < FILL_AHEAD
                && let Some(bytes) = window.get(at..at + key)
            {
                let (h, tag) = Self::hash_tag::<TAGGED>(bytes, 0, bits, tag_mask);
                prefetch(buckets, h & mask);
                batch[n] = (h & mask, (first + at as u32) | tag);
                n += 1;
                at += step;
            }
            for &(h, value) in &batch[..n] {
                push(&mut buckets[h & mask], value);
            }
            if n < FILL_AHEAD {
                return;
            }
        }
    }

    /// Starts loading the bucket of `pos` into the cache.
    #[inline]
    pub(super) fn prefetch(&self, data: &[u8], pos: usize) {
        prefetch(
            &self.slots,
            slot_hash::<LEN>(data, pos, self.bits) * self.ways,
        );
    }

    #[inline]
    pub(super) fn bucket(&self, data: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
        self.bucket_at(slot_hash::<LEN>(data, pos, self.bits))
    }

    #[inline]
    fn bucket_at(&self, h: usize) -> impl Iterator<Item = usize> + '_ {
        let (floor, shift, low, mask) = (self.floor as usize + 1, self.shift, self.low, self.value_mask());
        self.slots[h * self.ways..(h + 1) * self.ways]
            .iter()
            .map_while(move |&slot| ((slot & mask) as usize).checked_sub(floor).map(|p| p << shift))
            .filter(move |&p| p >= low)
    }

    /// [`Index::bucket`] without the candidates whose tag shows they match fewer than
    /// `TAG_MIN` bytes at `pos` (all of them if the index keeps no tags).
    #[inline(always)]
    pub(super) fn bucket_tagged(&self, data: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
        let (h, tag) = Self::hash_tag::<true>(data, pos, self.bits, self.tag_mask);
        self.tagged_at(h, tag)
    }

    /// The candidates of bucket `h` with the tag bits `tag`.
    #[inline(always)]
    fn tagged_at(&self, h: usize, tag: u32) -> impl Iterator<Item = usize> + '_ {
        let (floor, shift, low, mask) = (self.floor as usize + 1, self.shift, self.low, self.value_mask());
        self.slots[h * self.ways..(h + 1) * self.ways]
            .iter()
            .map_while(move |&slot| {
                ((slot & mask) as usize).checked_sub(floor).map(|p| (slot & !mask == tag, p << shift))
            })
            .filter_map(move |(same, p)| (same && p >= low).then_some(p))
    }

    /// [`Index::bucket_tagged`] of a short key already loaded in `word`.
    #[inline(always)]
    pub(super) fn tagged_bucket_of(&self, word: u64) -> impl Iterator<Item = usize> + '_ {
        const { assert!(LEN <= 8) };
        let (h, tag) = if Self::TAGS {
            split_product::<LEN, TAG_MIN>(product(word, LEN), self.bits)
        } else {
            (hash(word, LEN, self.bits), 0)
        };
        self.tagged_at(h, tag & self.tag_mask)
    }

    /// [`Index::bucket`] of the bytes whose first eight (zero past the end) are `word`, in a
    /// table without tags (the greedy parser's: text), whose values need no mask (the mask
    /// cost level 1 0.8% more instructions on mostly new text).
    #[inline]
    pub(super) fn untagged_bucket_of(&self, word: u64) -> impl Iterator<Item = usize> + '_ {
        const { assert!(LEN <= 8) };
        debug_assert!(!self.tagged());
        let (floor, shift, low) = (self.floor as usize + 1, self.shift, self.low);
        self.slots[hash(word, LEN, self.bits) * self.ways..][..self.ways]
            .iter()
            .map_while(move |&slot| (slot as usize).checked_sub(floor).map(|p| p << shift))
            .filter(move |&p| p >= low)
    }
}

/// Evenly spaced positions: first, step and count.
type Run = (usize, usize, usize);

/// The positions from `first` up to `last` that step by `dense` within `lo..hi` and by `far`
/// elsewhere, as runs.
pub(super) fn stepped_runs(
    first: usize,
    last: usize,
    (lo, hi): (usize, usize),
    dense: usize,
    far: usize,
) -> Vec<Run> {
    #[allow(clippy::disallowed_methods)] // three runs at most
    let mut runs = Vec::with_capacity(3);
    let mut pos = first;
    while pos <= last {
        let (step, end) = if pos < lo {
            (far, lo)
        } else if pos < hi {
            (dense, hi)
        } else {
            (far, usize::MAX)
        };
        let count = (end.min(last + 1) - pos).div_ceil(step);
        #[allow(clippy::disallowed_methods)] // three runs at most (`with_capacity(3)`)
        runs.push((pos, step, count));
        pos += count * step;
    }
    runs
}

/// Insertions [`fill_slots`] looks ahead: about the latency of a memory access.
const FILL_AHEAD: usize = 64;

/// Tables smaller than this many slots (1 MiB) stay in cache and are filled directly.
const PREFETCH_MIN_SLOTS: usize = 1 << 18;

/// Puts each position first in its bucket (`(bucket, position)` pairs, in order), asking for
/// every bucket `FILL_AHEAD` insertions before writing it: index tables are mostly larger than
/// the cache, and waiting for one bucket at a time made filling them memory-bound.
fn fill_slots(slots: &mut [u32], ways: usize, hashed: impl Iterator<Item = (usize, u32)>) {
    match ways {
        1 => fill_buckets::<1>(slots, hashed),
        2 => fill_buckets::<2>(slots, hashed),
        4 => fill_buckets::<4>(slots, hashed),
        8 => fill_buckets::<8>(slots, hashed),
        _ => {
            for (h, value) in hashed {
                push_front(&mut slots[h * ways..(h + 1) * ways], value);
            }
        }
    }
}

/// [`fill_slots`] for buckets of `WAYS` slots.
fn fill_buckets<const WAYS: usize>(slots: &mut [u32], hashed: impl Iterator<Item = (usize, u32)>) {
    let push = |bucket: &mut [u32; WAYS], value: u32| {
        bucket.copy_within(..WAYS - 1, 1);
        bucket[0] = value;
    };
    let (buckets, _) = slots.as_chunks_mut::<WAYS>();
    if buckets.len() * WAYS < PREFETCH_MIN_SLOTS {
        for (h, value) in hashed {
            push(&mut buckets[h], value);
        }
        return;
    }
    let mut ring = [(0, 0); FILL_AHEAD];
    let mut n = 0;
    for (h, value) in hashed {
        prefetch(buckets, h);
        let (old_h, old_value) = core::mem::replace(&mut ring[n % FILL_AHEAD], (h, value));
        if n >= FILL_AHEAD {
            push(&mut buckets[old_h], old_value);
        }
        n += 1;
    }
    for k in n.saturating_sub(FILL_AHEAD)..n {
        let (h, value) = ring[k % FILL_AHEAD];
        push(&mut buckets[h], value);
    }
}

/// Inserts the positions `start..end` of `data` into `index` in order.
#[inline(always)]
pub(super) fn insert_range<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    (start, end): (usize, usize),
) {
    if !index.insert_direct(data, (start, end), 1, usize::MAX) {
        for p in start..end {
            index.insert(data, p);
        }
    }
}

/// [`insert_range`] for the optimal parser's path, whose ranges include long copies: into a
/// table without a shift, the positions whose hashed bytes lie inside the data in one loop out
/// of line ([`Index::fill_inside`]; level 5 took 6-11% fewer instructions on light edits of
/// medium-size text), the rest one at a time. Also into tables that fit the cache: the inline
/// loop took 36 instructions a position of the long target index, this one 20. The greedy
/// parser keeps [`insert_range`]: with this in it, heavily edited text took up to 1.2% more
/// instructions at level 0, also where the loop never ran.
#[inline(always)]
pub(super) fn insert_path_range<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    range: (usize, usize),
) {
    if index.shift == 0 {
        insert_range_large(index, data, range);
    } else {
        insert_range(index, data, range);
    }
}

/// [`insert_path_range`] into a table without a shift.
#[inline(never)]
fn insert_range_large<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    (start, end): (usize, usize),
) {
    if start >= end {
        return;
    }
    let body = Index::<LEN, TAG_MIN>::inside(data, (start, 1, end - start));
    let keys = (index.bits, index.tag_mask, index.floor);
    let done = if index.tagged() {
        Index::<LEN, TAG_MIN>::fill_inside_with::<true>(&mut index.slots, index.ways, data, (start, 1, body), keys, false)
    } else {
        Index::<LEN, TAG_MIN>::fill_inside_with::<false>(&mut index.slots, index.ways, data, (start, 1, body), keys, false)
    };
    let from = if done { start + body } else { start };
    for p in from..end {
        index.insert(data, p);
    }
}

/// Starts loading `slots[at]` into the cache without waiting for it.
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn prefetch<T>(slots: &[T], at: usize) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse"))]
    if let Some(slot) = slots.get(at) {
        // SAFETY: built where the target enables SSE; a prefetch only hints the cache: it neither
        // reads into the program nor faults, and the address is that of a live element anyway.
        unsafe {
            core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(
                core::ptr::from_ref(slot).cast(),
            );
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse")))]
    let _ = (slots, at);
}

/// Puts slot value `value` first in `bucket`, shifting older entries down and dropping the
/// oldest.
#[inline]
fn push_front(bucket: &mut [u32], value: u32) {
    match bucket {
        [a, b] => *b = *a,
        [a, b, c, d] => {
            *d = *c;
            *c = *b;
            *b = *a;
        }
        _ => bucket.copy_within(..bucket.len() - 1, 1),
    }
    bucket[0] = value;
}

pub(super) type BaseIndex = Index<BASE_HASH_LEN, MIN_BASE_COPY>;
/// Long strings of the base at every `LONG_STRIDE`th position: matches that the short index
/// loses among many repeats of common strings. Tagged as the short index (binary data): the
/// strings searched for are mostly not in the base, and without tags 93-95% of the long index's
/// candidates in heavily changed executables were other strings in the same bucket, each read
/// a cache miss.
pub(super) type LongIndex = Index<LONG_HASH_LEN, MIN_BASE_COPY>;
pub(super) const LONG_HASH_LEN: usize = 16;
pub(super) const LONG_STRIDE: usize = 8;

/// The long index's stride over `len` bytes of base: `LONG_STRIDE` up to 512 MiB (with tables
/// of `2^index_bits` positions, the default [`MAX_SLOTS_LOG2`]), beyond that no more positions
/// than its table holds (more were overwritten, after costing the time).
pub(super) const fn long_stride(len: usize, index_bits: u32) -> usize {
    let fit = len >> index_bits;
    if fit > LONG_STRIDE { fit } else { LONG_STRIDE }
}
/// Changed regions of the base from this size on get the long index.
pub(super) const LONG_MIN_REGION: usize = 1 << 20;
pub(super) type TargetIndex = Index<{ MIN_TARGET_COPY + 1 }>;
/// Long strings of the new data, for repeats the short target index loses among recent
/// occurrences of common strings (records of structured data, repeated blocks of code).
pub(super) type LongTargetIndex = Index<LONG_TARGET_LEN>;
pub(super) const LONG_TARGET_LEN: usize = 12;
pub(super) const LONG_TARGET_WAYS: usize = 2;
