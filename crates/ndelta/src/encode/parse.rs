//! The parsers: the greedy and optimal searches of one window for copies and literals
//! ([`Parser`]), with the tuning constants they read.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Binary segments at the fastest level are this many powers of two larger: 2 MiB, on any
/// thread count, which decodes in about 2 ms (several per decoding thread). Before, they
/// were cut by thread count: one stream on one thread, which also decoded on one thread
/// (gh ARM64, 39 MB: 53 ms on 1-32 threads of a Zen 5) and was larger. Against that, 106
/// executable tuning pairs (latest updates, 3-235 MB, 5 platforms): median -3.9% (p90 +0.1%,
/// worst +1.6%), encode +4% instructions; against 8 threads' cut (256 KiB-2 MiB) median
/// -0.1%, total -0.2%. 1 MiB was no smaller and encoded in 1.3x the instructions; 4 MiB was
/// larger (median +0.9%).
pub(super) const SCAN_SEGMENT_GROWTH: u32 = 1;

/// A match on a cheap candidate this long is taken by [`Parser::scan`] without a search.
const SCAN_EARLY: usize = 4;

/// Positions [`Parser::scan`] looks ahead before taking a match, and of those how many with
/// a search.
const SCAN_LAZY: usize = 2;
const SCAN_LAZY_SEARCH: usize = 1;

/// Bytes after a position where the diagonal resuming makes [`Parser::scan`] take the
/// position as a literal without a search: a changed field.
const SCAN_RESUME: usize = 4;

/// Positions at each end of a copy [`Parser::scan`] adds to the target index.
const SCAN_TARGET_EDGE: usize = 4;

/// A parse that may give up does so beyond this many operations or literals: no fast-layout
/// delta that large comes out at `LAZY_INDEX_ACCEPT` bytes.
const ABANDON_OPS: usize = 128;
const ABANDON_LITERALS: usize = 256;

/// The same for the optimal parser, which gave up on no near-only try that would have been
/// kept (fresh3 data 1.2x faster at level 3, wk and curl 1.1x).
const OPTIMAL_ABANDON_OPS: usize = 32;
const OPTIMAL_ABANDON_LITERALS: usize = 128;

/// Shortest approximate run the level 3 parse of heavily changed binary data takes as one
/// copy, the share of matching bytes it maximizes, and exact stretches it ends before.
/// fresh3 binaries (2 threads): +0.3% for 1.29x; fb -0.1%, hb -0.8%, bis/r -0.5%, bin
/// unchanged (too little changed for the gate).
pub(super) const APPROXIMATE_RUN: usize = 48;

/// [`Config::field_runs`] at the default level: Arch tuning binaries (48 pairs) −0.23% and 25%
/// faster to encode, Electron −1.5%, gh −1.8%, Chrome +0.45% (twice as fast); at L5 mixed
/// (Electron +2.1%), so not there.
pub(super) const FIELD_RUN: usize = 32;

/// [`Config::parse_work`] of levels 0, 1 and 2-3, fitted to one-thread encodes of the fair12-14
/// tuning pairs with new text of at least 256 KB (434 pairs, 3->4 and 0->4; instructions at 12
/// a nanosecond; least mean |log| error): per byte 2.0 + 731 u, 4.0 + 1,231 u and 11.7 + 9,340
/// u instructions for the share `u` of samples unmatched ([`Shared::missing_share`]); levels 0-3
/// predicted/measured median 1.00, p10-p90 0.66-1.78, 0.59-1.82, 0.49-1.80 and 0.48-1.88,
/// where the share read from each sample's own few positions, with a floor of 40 per mille
/// below which it did not count, gave 0.52-7.7, 0.44-3.2, 0.33-4.5 and 0.31-4.8.
pub(super) const RAW_WORK: (u64, u64) = (170, 61);
pub(super) const GREEDY_WORK: (u64, u64) = (333, 103);
pub(super) const OPTIMAL_WORK: (u64, u64) = (976, 778);

/// [`Config::text_segment_log`] below level 5.
pub(super) const TEXT_SEGMENT_LOG: u32 = 20;

/// New data just before a text window that the greedy parse indexes in full
/// ([`Shared::parse_after`]), and the stride it indexes the new data before that at: mostly new
/// JSON of 4.4 MB at level 1 in windows of 1 MiB on 8 threads 1.0% larger than one stream for
/// 1.18x the instructions; only the 1 MiB before, 7.3%; all of it, 0.35% for 1.46x.
pub(super) const GREEDY_PREFIX: usize = 256 << 10;
pub(super) const GREEDY_FAR_STRIDE: usize = 4;
/// ...at most this many positions of it (the stride grows on large data).
pub(super) const GREEDY_FAR_POSITIONS: usize = 1 << 20;
/// Nanoseconds a position of a window's prefill takes ([`Shared::prefix_pays`]) at the optimal
/// and the greedy levels: the instructions prefixed windows took beyond one stream's parse,
/// fitted to their prefill, unmatched and all bytes (69 parses of 2-22 MB text at levels 1-3
/// on two threads), were 95 a position at levels 2 and 3 and 40 at level 1 (the disassembly's
/// loop alone: 50-70). The new data's repeats, which the windows find in the data before them,
/// added nothing to it (0-4 instructions a repeated byte). Kept after the long index's prefill
/// went to every `LONG_STRIDE`th position: at levels 2-3 the threshold also stands for where
/// the windows parsed apart come out heavy enough for [`Shared::encode_windows`] to parse them
/// prefixed after all, which the sampled share cannot tell better (LOG 2026-11-06 "prefixed
/// windows' fallback"); priced at the cheaper prefill, more light edits took the prefixed
/// parse (62 pairs near the threshold, time over the faster choice 1.033 -> 1.045-1.135).
pub(super) const PREFILL_WORK: u64 = 8;
pub(super) const GREEDY_PREFILL_WORK: u64 = 3;
/// New data before a text window that its parse indexes ([`Shared::parse_after`]).
pub(super) const WINDOW_PREFIX: usize = 4 << 20;
/// Of the new data before that, every this many positions go to the long-string index...
pub(super) const FAR_PREFIX_STRIDE: usize = 4;
/// ...but no more than this many per window (the stride grows on very large data).
pub(super) const FAR_PREFIX_POSITIONS: usize = 4 << 20;

/// Percentage of the windows coded apart that the stream of windows copying from the ones
/// before must come within to be kept: it decodes on one thread (iptv CSV −1.6%, decode 8.6 →
/// 17.3 ms; covid CSV −26%).
pub(super) const PREFIX_GAIN: usize = 85;

/// Text windows are parsed again copying from the ones before only where the delta is at
/// least `1 / PREFIX_NEW_SHARE` of the new data (heavily changed or new text).
pub(crate) const PREFIX_NEW_SHARE: usize = 50;
const APPROXIMATE_RUN_SHARE: usize = 80;
const APPROXIMATE_RUN_EXACT: usize = 32;

/// Level 3 takes copies of `GOOD` bytes `GOOD_AHEAD` nodes after the first is found, in
/// text of up to `GOOD_MAX_LEN` bytes: the larger inputs (records of JSON and XML) lost up
/// to 2% with it. Level 3, 1 thread (size, encode speed): fresh3 source +0.59% 1.44x,
/// documents +0.16% 1.13x, data +0.02%; mdn sample -0.06% 1.13x, hopairs -0.24%, db pairs
/// +0.04% 1.08x; the larger lists unchanged. (64: source -0.04% 1.31x, documents 1.08x.)
pub(super) const GOOD: usize = 48;
const GOOD_AHEAD: usize = 4;
pub(super) const GOOD_MAX_LEN: usize = 1 << 20;

/// Block of [`Parser::approximate_extension`].
const FOLLOW_BLOCK: usize = 16;

/// Matching bytes per `FOLLOW_BLOCK` that let the fastest level's scan follow a diagonal
/// approximately (its coding has approximate copies).
pub(super) const FOLLOW: usize = 10;

/// A copy [`Parser::scan`] found: score, source, bytes taken back from the literals and
/// length including them.
type Found = Option<(i64, Src, usize, usize)>;

const WINDOW: usize = 1 << 12;
/// Literals [`Parser::diagonal_detour`] may spend to get back on the diagonal.
const DETOUR_LITERALS: usize = 4;
const INF: u32 = u32::MAX;
/// Length values whose prices the parser keeps as rows: as many as the levels from 3 on
/// offer at every length (`Config::all_lengths`; at 64 the longer ones, priced one at a time,
/// took 7% of level 3's encode on text with much new in it).
const LEN_ROW: usize = 128;
/// Positions ahead of the optimal parser whose index buckets it prefetches.
const PREFETCH_AHEAD: usize = 8;

#[derive(Clone, Copy, Debug)]
pub(super) struct Cand {
    pub(super) src: Src,
    pub(super) len: usize,
    pub(super) back: usize,
}

/// Base matches found in the optimal parser's current block, by diagonal: where each
/// starts in the new data (extended back as far as it matches) and ends.
#[derive(Default)]
pub(super) struct Runs {
    /// Block start, base position minus new position, start and end.
    slots: Vec<(usize, usize, usize, usize)>,
}

/// Slots of [`Runs`].
const RUNS: usize = 64;

impl Runs {
    #[allow(clippy::cast_possible_truncation)]
    fn slot(diagonal: usize) -> usize {
        ((diagonal as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - RUNS.ilog2())) as usize
    }

    /// Start and end of the run found in block `block` that base position `p` continues at
    /// new position `i`, if any.
    #[inline]
    fn get(&self, block: usize, p: usize, i: usize) -> Option<(usize, usize)> {
        let diagonal = p.wrapping_sub(i);
        let &(b, d, from, end) = self.slots.get(Self::slot(diagonal))?;
        (b == block && d == diagonal && from <= i && i < end).then_some((from, end))
    }

    /// Notes the match of `len` bytes at base position `p` and new position `i`, extended back
    /// by `back`.
    #[inline]
    #[allow(clippy::disallowed_methods)] // `RUNS`, a constant
    fn put(&mut self, block: usize, p: usize, i: usize, back: usize, len: usize) {
        if self.slots.is_empty() {
            self.slots = vec![(usize::MAX, 0, 0, 0); RUNS];
        }
        let diagonal = p.wrapping_sub(i);
        self.slots[Self::slot(diagonal)] = (block, diagonal, i - back, i + len);
    }
}

/// The last operation on the cheapest known path to a node: the node it starts from, and
/// its source (`None`: a literal) and length. The cost of that path is kept apart, so that
/// offering a copy at many lengths is a minimum over a row of prices.
#[derive(Clone, Copy, Debug)]
pub(super) struct Link {
    from: u32,
    len: u32,
    src: Option<Src>,
}

const UNLINKED: Link = Link {
    from: 0,
    len: 0,
    src: None,
};

/// Index of the static length table copies from `src` use, in [`fast_length_rows`].
const fn kind_index(src: Src) -> usize {
    match src {
        Src::Rep(0) => 0,
        Src::Rep(DIAGONAL) => 2,
        Src::Rep(_) => 1,
        Src::Base(_) => 3,
        Src::Target(_) => 4,
    }
}

/// The static length prices of each [`kind_index`], by length below `LEN_ROW`.
fn fast_length_rows() -> &'static [[u32; LEN_ROW]; 5] {
    static ROWS: crate::sync::Once<[[u32; LEN_ROW]; 5]> = crate::sync::Once::new();
    ROWS.get_or_init(|| {
        let prices = crate::fast::prices();
        [
            Src::Rep(0),
            Src::Rep(1),
            Src::Rep(DIAGONAL),
            Src::Base(0),
            Src::Target(1),
        ]
        .map(|src| {
            let table = prices.lengths_for(src);
            core::array::from_fn(|l| crate::fast::Prices::length_in(table, l.max(1)))
        })
    })
}

/// Offers `link` at length `l` of the nodes `costs` and `links` start at, for `cost`.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn offer(costs: &mut [u32], links: &mut [Link], l: usize, cost: u32, link: Link) {
    if cost < costs[l] {
        costs[l] = cost;
        links[l] = Link {
            len: l as u32,
            ..link
        };
    }
}

/// Whether any of the lengths from `first` on, one per price in `row`, each for `head` plus
/// its price, would cost less than `costs` has.
#[inline(always)]
fn lowers_row(costs: &[u32], first: usize, head: u32, row: &[u32]) -> bool {
    row.iter().zip(&costs[first..]).any(|(&price, &cost)| head + price < cost)
}

/// Offers `link` at the lengths from `first` on, one per price in `row`, each for `head`
/// plus its price.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn offer_row(
    costs: &mut [u32],
    links: &mut [Link],
    first: usize,
    head: u32,
    row: &[u32],
    link: Link,
) {
    let costs = &mut costs[first..first + row.len()];
    let links = &mut links[first..first + row.len()];
    for (l, ((cost, slot), &price)) in costs.iter_mut().zip(links.iter_mut()).zip(row).enumerate() {
        let offered = head + price;
        if offered < *cost {
            *cost = offered;
            *slot = Link {
                len: (first + l) as u32,
                ..link
            };
        }
    }
}

pub(super) struct Parser<'a> {
    pub(super) base: &'a [u8],
    pub(super) new: &'a [u8],
    /// The adaptive model the parse prices with and codes its operations with as it goes,
    /// if it is not priced with the static tables. Those leave the coding to whoever needs it
    /// (level 2 keeps text in the fast layout, level 3 codes both layouts from the operations);
    /// starting a model they never read took ~10,000 instructions (56 KB) per parse.
    pub(super) coder: Option<Box<Coder>>,
    /// The base index's step where blocks of `new` may be coded as
    /// literals without being parsed ([`Parser::dead_end`]; 0: never), their size, and what is
    /// known of each (0 not yet judged, 1 dead, 2 parsed), and whether the check also consults the
    /// long indexes and the suffix array ([`Shared::stretch_high`]).
    pub(super) dead: (usize, usize, Vec<u8>, bool),
    pub(super) st: State,
    pub(super) base_index: &'a BaseIndex,
    pub(super) long_index: Option<&'a LongIndex>,
    pub(super) target_index: TargetIndex,
    pub(super) long_target: Option<LongTargetIndex>,
    pub(super) costs: Vec<u32>,
    pub(super) links: Vec<Link>,
    pub(super) states: Vec<State>,
    pub(super) cands: Vec<Cand>,
    /// Base and target matches found in the current block ([`Parser::candidates`]).
    pub(super) runs: [Runs; 2],
    pub(super) path: Vec<(Option<Src>, usize)>,
    pub(super) sa: Option<&'a crate::sa::SaIndex>,
    pub(super) sa_buf: core::cell::RefCell<Vec<(usize, usize)>>,
    pub(super) cfg: Config,
    pub(super) misses: usize,
    /// The greedy parse's short detours from the anchored alignment that came back near it,
    /// and all whose end it saw (back near it, or a long base copy elsewhere), each counted
    /// once more: the share of leavings [`Pick::offer_raw`] charges coming back for.
    pub(super) returns: (u32, u32),
    /// Position of the block the optimal parser is working on.
    pub(super) block_start: usize,
    pub(super) ops: Vec<(Option<Src>, usize)>,
    /// Where this parser's part of the new data starts within all of it.
    pub(super) offset: usize,
    /// Length of all of the new data.
    pub(super) full_len: usize,
    /// Set when this parse gives up: it already holds too much to be the small delta it was
    /// tried for (see [`Shared::with_abandon`]).
    pub(super) abandon: Option<&'a core::sync::atomic::AtomicBool>,
    /// Bytes at the start and at the end of the whole new data that equal those of the base.
    pub(super) prefix: usize,
    pub(super) suffix: usize,
    /// Dense index of the base around where this parse left diagonals.
    pub(super) near: Option<Near>,
    /// Shortest approximate run along the diagonal the parser takes as one copy (0: none).
    pub(super) approx_min: usize,
    /// Whether the parse took an approximate copy.
    pub(super) inexact: bool,
    /// Whether the scan parse extended a copy approximately along its diagonal.
    pub(super) followed: bool,
    /// Diagonal and position before which no approximate run starts on it.
    pub(super) approx_checked: (usize, usize),
    /// See `Config::copy_price`.
    pub(super) op_cost: u32,
    /// See `Config::rep_enough`.
    pub(super) rep_enough: usize,
    /// x86-64 code ranges of the base (their [`crate::approx::zones`]) and the shortest run along
    /// a diagonal whose differing bytes all lie in reference fields that is taken as one
    /// approximate copy (0: never).
    pub(super) code: &'a [(usize, usize)],
    /// Where the targets of its references may lie ([`crate::filter::x86_target_end`]).
    pub(super) targets: usize,
    pub(super) field_min: usize,
    /// The virtual address range of a PE image (absolute pointers into it; empty if none).
    pub(super) image: (u64, u64),
    /// Copies this long end the block `GOOD_AHEAD` nodes after the first is found (0: only
    /// `nice` ones end it, at once).
    pub(super) good: usize,
    /// Where the optimal parse starts in `new` (the data before it can be copied from).
    pub(super) begin: usize,
    /// Dictionary words found at a node (reused).
    pub(super) words: Vec<(u32, u8, usize)>,
    /// Whether the parse offers dictionary words (text at the levels that use them).
    pub(super) dict: bool,
}

/// A parse's adaptive model and the coder of its operations ([`Parser::coder`]). Boxed: the
/// parser is moved around, and the model is larger than the rest of it.
pub(super) struct Coder {
    pub(super) model: PricedModel,
    pub(super) enc: Encoder,
}

/// A parser's dense index of the parts of the base it needed: the blocks around each base
/// position where its parse left a diagonal, indexed when first needed. With it the shared
/// index can be sparse everywhere: a dense index over all of the base between the first and
/// the last edit cost most of the encode on large files with edits throughout, and its
/// short matches far from the diagonal led the greedy parser astray (L1 sizes: data -16%,
/// tarballs -11%, curl -13%, sample -0.8%).
pub(super) struct Near {
    index: BaseIndex,
    /// One bit per block of `1 << NEAR_BLOCK_LOG` base bytes: whether it is indexed.
    touched: Vec<u64>,
    /// The blocks around the last two blocks asked for are indexed.
    last: [usize; 2],
    dense: usize,
    far: usize,
}

/// The shared index stride and the edges of target copies indexed for text at the levels
/// with `text_touch`. Level 3, 1 thread, vs the dense shared index of the changed region
/// and all of target copies indexed (size, encode speed): fresh3 source -1.7% 0.9x, documents
/// +0.2% 1.0x, data -3.2% 1.3x; mdn sample +0.2% 1.0x, hopairs +0.1% 1.7x, db pairs -0.5%
/// 1.3x, swagger -1.8% 1.2x, curl -1.0% 1.0x, wiktionary -0.6% 1.1x. Binary data lost
/// (fb +0.2%, 0.9x).
pub(super) const TEXT_FAR_STRIDE: usize = 8;

/// At the fast levels the far index holds at most this many positions per byte of the region
/// around the edits (once its stride is coarser than the level's).
pub(super) const FAR_PER_REGION: usize = 1;
pub(super) const TEXT_TARGET_EDGE: usize = 256;

/// Bases from this size on get a sparse shared index and dense parser-own ones, at the
/// levels that ask for that.
pub(super) const TOUCH_MIN: usize = 1 << 14;

/// Binary data gets the parser-own indexes only where the base between the edits is this
/// many times larger than the new data.
pub(super) const BINARY_TOUCH_RATIO: usize = 2;

/// Binary bases from this size on get the parser-own indexes anyway: the serial build of a
/// dense shared index took longer than the parsers' own (fresh3 binaries 3 threads: -1.7%,
/// 1.04x faster; 10 MB executables were 5% slower).
pub(super) const BINARY_TOUCH_MIN: usize = 16 << 20;

/// Blocks of the base a parser indexes densely, and how many on each side of the one
/// around the position that needs it.
const NEAR_BLOCK_LOG: u32 = 9;
const NEAR_SIDE: usize = 1;

/// Positions of one block a parser indexes at once (all of them at the dense stride of 4).
pub(super) const NEAR_BATCH: usize = 1 << (NEAR_BLOCK_LOG - 2);

/// A parser's dense index holds at most `1 << NEAR_SPAN_LOG` positions' worth of buckets,
/// and no more than `NEAR_SPAN_CHANGED` times the changed bytes would fill.
const NEAR_SPAN_LOG: u32 = 17;
const NEAR_SPAN_CHANGED: usize = 2;
const NEAR_SPAN_MIN: usize = 1 << 12;

impl Near {
    /// An empty index for a parser over `changed` new bytes, with the shared index holding
    /// every `far`th position and this one every `dense`th of the others.
    #[allow(clippy::disallowed_methods)] // a bit a block of the base
    pub(super) fn new(base: &[u8], dense: usize, far: usize, changed: usize, tags: bool) -> Self {
        let span = (base.len() / dense)
            .min(1 << NEAR_SPAN_LOG)
            .min((changed * NEAR_SPAN_CHANGED / dense).max(NEAR_SPAN_MIN));
        Self {
            index: Index::with_tags(span, 4, base.len(), tags, MAX_SLOTS_LOG2),
            touched: vec![0; (base.len() >> NEAR_BLOCK_LOG) / 64 + 1],
            last: [usize::MAX; 2],
            dense,
            far,
        }
    }

    /// Indexes the blocks around base position `p` not indexed yet.
    #[inline]
    fn touch(&mut self, base: &[u8], p: usize) {
        let b = p >> NEAR_BLOCK_LOG;
        if self.last.contains(&b) {
            return;
        }
        self.last = [b, self.last[0]];
        self.touch_blocks(base, b);
    }

    #[inline(never)]
    fn touch_blocks(&mut self, base: &[u8], b: usize) {
        for block in b.saturating_sub(NEAR_SIDE)..=b + NEAR_SIDE {
            let start = block << NEAR_BLOCK_LOG;
            let (word, bit) = (block / 64, 1u64 << (block % 64));
            if start >= base.len() || self.touched[word] & bit != 0 {
                continue;
            }
            self.touched[word] |= bit;
            let end = (start + (1 << NEAR_BLOCK_LOG)).min(base.len());
            if self.index.insert_spaced(base, (start, end), self.dense, self.far)
                || self.index.insert_direct(base, (start, end), self.dense, self.far)
            {
                continue;
            }
            // `insert_block` takes at most `NEAR_BATCH` positions at a time.
            let step = NEAR_BATCH * self.dense;
            for from in (start..end).step_by(step) {
                let range = (from, (from + step).min(end));
                self.index.insert_block(base, range, self.dense, self.far);
            }
        }
    }
}

impl Parser<'_> {
    /// The literal context of position `i`: the bytes before, the x86 field slot and the
    /// byte three before ([`crate::codec::Model::encode_literal`]).
    fn literal_context(model: &Model, new: &[u8], i: usize) -> (u16, u8, u64) {
        (
            crate::codec::lit_pair(new, i),
            model.literal_slot(new, i),
            crate::codec::older_bytes(new, i),
        )
    }

    #[allow(clippy::disallowed_methods)] // encoder: the candidates of one position, a few
    fn push_cand(cands: &mut Vec<Cand>, src: Src, len: usize, back: usize) {
        if let Some(c) = cands.iter_mut().find(|c| c.src == src && c.back == back) {
            c.len = c.len.max(len);
        } else {
            cands.push(Cand { src, len, back });
        }
    }

    /// Adds the target copy from `p` of `len` bytes at `i`, extended back (`target_back`)
    /// within the block that starts at `floor`. Returns how far back.
    #[inline]
    fn push_target(&self, cands: &mut Vec<Cand>, i: usize, p: usize, floor: usize, len: usize) -> usize {
        let back = if self.cfg.target_back {
            let k = (i - floor).min(p);
            common_suffix(&self.new[p - k..p], &self.new[i - k..i])
        } else {
            0
        };
        Self::push_cand(cands, Src::Target(i - p), len + back, back);
        back
    }

    /// Candidates the state names without a search: the repeats, the diagonal and the last
    /// four target distances.
    #[allow(clippy::disallowed_methods)] // encoder: the candidates of one position, a few
    fn repeat_candidates(&self, st: &State, i: usize, rest: &[u8], cands: &mut Vec<Cand>) {
        for k in 0..REPS {
            let p = st.reps[k];
            if st.reps[..k].contains(&p) || p >= self.base.len() {
                continue;
            }
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                cands.push(Cand {
                    src: Src::Rep(k),
                    len,
                    back: 0,
                });
            }
        }
        if let Some(p) = st.diagonal()
            && p < self.base.len()
            && !st.reps.contains(&p)
        {
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                cands.push(Cand {
                    src: Src::Rep(DIAGONAL),
                    len,
                    back: 0,
                });
            }
        }
        // Only the adaptive layout names older target distances cheaply.
        let older = if self.cfg.fast_prices() || !self.cfg.older_targets {
            0
        } else {
            OLDER_TARGETS
        };
        for dist in
            core::iter::once(st.target_dist()).chain(st.older_targets().into_iter().take(older))
        {
            if dist != 0 && dist <= i {
                let len = match_len(&self.new[i - dist..], rest);
                if len >= st.min_len(Src::Target(dist)) {
                    Self::push_cand(cands, Src::Target(dist), len, 0);
                }
            }
        }
    }

    /// Collects copy candidates at `i`, longest per source. Base matches the block found
    /// before, further along the same run, are left out: extended back as far as they match,
    /// they start at the same node with the same source and end at the same place, so their
    /// relaxations were all made already. Returns whether any candidate was found, left out
    /// or not.
    #[inline(never)]
    #[allow(clippy::too_many_lines)] // lookups inline: in helpers, level 3 took 0.3% longer
    fn candidates(
        &self,
        st: &State,
        i: usize,
        floor: usize,
        search: bool,
        cands: &mut Vec<Cand>,
        runs: &mut [Runs; 2],
    ) -> bool {
        cands.clear();
        let [runs, target_runs] = runs;
        // The longest left-out candidate, counting the bytes taken back.
        let known = core::cell::Cell::new(0);
        let rest = &self.new[i..(i + self.cfg.nice).min(self.new.len())];
        self.repeat_candidates(st, i, rest, cands);
        let mut base_cand = |p: usize, cands: &mut Vec<Cand>| {
            if p >= self.base.len() || st.reps.contains(&p) {
                return;
            }
            // Fewer matching bytes make no candidate, and no run in which `i` lies this far
            // from the end (a run's bytes all match): on executables, half the lookups.
            if let (Some(a), Some(b)) = (self.base.get(p..p + MIN_BASE_COPY), rest.get(..MIN_BASE_COPY))
                && a != b
            {
                return;
            }
            if let Some((from, end)) = runs.get(floor, p, i) {
                if end - i >= MIN_BASE_COPY {
                    known.set(known.get().max(end - from));
                }
                return;
            }
            let len = match_len(&self.base[p..], rest);
            if len >= MIN_BASE_COPY {
                let k = (i - floor).min(p);
                let back = common_suffix(&self.base[p - k..p], &self.new[i - k..i]);
                runs.put(floor, p, i, back, len);
                Self::push_cand(cands, Src::Base(p - back), len + back, back);
            }
        };
        // Not the diagonal that aligns the two ends: on tuning text, fonts, images and
        // executables it made no difference in total, but the delta of a large file swung by
        // up to 4% with a byte appended (a container body's tail), since it moves that diagonal.
        if let Some(p) = st.repeat_delta() {
            base_cand(p, cands);
        }
        // A long repeat or diagonal match is rarely beaten by anything the indexes find.
        if !search || known.get() >= self.rep_enough || cands.iter().any(|c| c.len >= self.rep_enough) {
            return known.get() > 0 || !cands.is_empty();
        }
        if let Some(sa) = self.sa {
            let mut found = core::mem::take(&mut *self.sa_buf.borrow_mut());
            found.clear();
            let min_len = if self.cfg.suffix_array { MIN_TARGET_COPY } else { TEXT_SA_MIN };
            // Longer lengths than these are not used: base candidates are compared again, target
            // ones cut at `rest`.
            let cap = rest.len().max(min_len).max(MIN_BASE_COPY);
            sa.matches(
                (self.base, self.new),
                i + self.offset,
                self.offset,
                (min_len, cap),
                self.cfg.sa_side,
                self.cfg.sa_steps,
                &mut found,
            );
            for &(p, len) in &found {
                if p < self.base.len() {
                    if len.min(self.base.len() - p) >= MIN_BASE_COPY {
                        base_cand(p, cands);
                    }
                } else {
                    let p = p - self.base.len() - self.offset;
                    Self::push_cand(cands, Src::Target(i - p), len.min(rest.len()), 0);
                }
            }
            *self.sa_buf.borrow_mut() = found;
        }
        if rest.len() >= BASE_HASH_LEN {
            // Text's indexes keep no tags and are looked up without their masking.
            if self.base_index.tagged() {
                for p in self.base_index.bucket_tagged(self.new, i) {
                    base_cand(p, cands);
                }
                if let Some(near) = &self.near {
                    for p in near.index.bucket_tagged(self.new, i) {
                        base_cand(p, cands);
                    }
                }
            } else {
                let word = read_u64(self.new, i);
                for p in self.base_index.untagged_bucket_of(word) {
                    base_cand(p, cands);
                }
                if let Some(near) = &self.near {
                    for p in near.index.untagged_bucket_of(word) {
                        base_cand(p, cands);
                    }
                }
            }
        }
        if let Some(long) = self.long_index
            && rest.len() >= LONG_HASH_LEN
        {
            for p in long.bucket_tagged(self.new, i) {
                base_cand(p, cands);
            }
        }
        if rest.len() > MIN_TARGET_COPY {
            for p in self.target_index.bucket(self.new, i) {
                if p >= i {
                    continue;
                }
                // Extended back, a target match is a run as base ones are (`target_runs`
                // keys the distance as `p - i`): in heavily and lightly changed text alike,
                // half of the target-index lookups found a run of this block again.
                if self.cfg.target_back
                    && let Some((from, end)) = target_runs.get(floor, p, i)
                {
                    debug_assert_eq!(i + match_len(&self.new[p..], rest), end, "target run at {i}");
                    if end - i >= MIN_TARGET_COPY {
                        known.set(known.get().max(end - from));
                    }
                    continue;
                }
                let len = match_len(&self.new[p..], rest);
                if len >= MIN_TARGET_COPY {
                    let back = self.push_target(cands, i, p, floor, len);
                    if self.cfg.target_back {
                        target_runs.put(floor, p, i, back, len);
                    }
                }
            }
        }
        if let Some(t) = self.long_target.as_ref()
            && rest.len() >= LONG_TARGET_LEN
        {
            for p in t.bucket(self.new, i) {
                if p >= i {
                    continue;
                }
                let len = match_len(&self.new[p..], rest);
                if len >= MIN_TARGET_COPY {
                    Self::push_cand(cands, Src::Target(i - p), len, 0);
                }
            }
        }
        known.get() > 0 || !cands.is_empty()
    }

    /// How much further a copy that already matched `done` bytes up to `at` keeps matching.
    fn extend(&self, st: &State, src: Src, at: usize, done: usize) -> usize {
        let rest = &self.new[at..];
        if let Src::Target(dist) = src {
            match_len(&self.new[at - dist..], rest)
        } else {
            let offset = st.base_offset(src).unwrap_or(usize::MAX) + done;
            let Some(b) = self.base.get(offset..) else {
                return 0;
            };
            // On the diagonal of the common suffix, everything from its start matches: only
            // the bytes before it need comparing (a small edit in a large file).
            let start = self.offset + at;
            let suffix_from = self.full_len - self.suffix;
            if self.suffix > 0
                && offset.wrapping_sub(start) == (self.base.len()).wrapping_sub(self.full_len)
            {
                let before = suffix_from.saturating_sub(start).min(rest.len());
                let len = match_len(b, &rest[..before]);
                if len == before {
                    return rest.len().min(b.len());
                }
                return len;
            }
            // Likewise on the diagonal of the common prefix, up to its end.
            if offset == start && start < self.prefix {
                let known = (self.prefix - start).min(rest.len()).min(b.len());
                return known + match_len(&b[known..], &rest[known..]);
            }
            match_len(b, rest)
        }
    }

    pub(super) fn min_len(src: Src) -> usize {
        match src {
            Src::Rep(_) => 1,
            Src::Base(_) => MIN_BASE_COPY,
            Src::Target(_) => MIN_TARGET_COPY,
        }
    }

    /// Finds the cheapest parse from `start` up to a point every path passes through,
    /// then encodes it. Returns the position reached.
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // encoder: the parse's state of one block, at most `WINDOW` positions, and operations of one stream (`crate::stream_held`)
    fn optimal_block(&mut self, start: usize) -> usize {
        let n = self.new.len();
        self.block_start = start;
        let limit = WINDOW.min(n - start);
        self.costs.clear();
        self.costs.push(0);
        self.links.clear();
        self.links.push(UNLINKED);
        self.states.clear();
        let mut cands = core::mem::take(&mut self.cands);
        let mut runs = core::mem::take(&mut self.runs);
        let mut furthest = 0;
        let mut end = limit;
        let mut j = 0;
        let mut good: Option<(usize, Cand, i64)> = None;
        while j < limit {
            if j > 0 && j == furthest {
                end = j;
                break;
            }
            if let Some((at, c, _)) = good
                && j >= at + GOOD_AHEAD
            {
                self.cands = cands;
                self.runs = runs;
                return self.take(start, at, c);
            }
            let i = start + j;
            self.prefetch(i);
            #[cfg(ndelta_research)]
            stats::add(20, 1 << crate::rc::PRICE_FRAC);
            if self.costs[j] == INF {
                self.states.push(self.st);
            } else {
                self.target_index.insert(self.new, i);
                if let Some(t) = self.long_target.as_mut() {
                    t.insert(self.new, i);
                }
                self.push_state(j);
                self.relax_literal(j, i);
                furthest = furthest.max(j + 1);
                self.touch_near(j, i);
                if let Some(len) = self
                    .field_run(j, i)
                    .or_else(|| if self.approx_min > 0 { self.approx_run(j, i) } else { None })
                {
                    self.cands = cands;
                    self.runs = runs;
                    return self.take_approximate(start, j, len);
                }
                let search = self.misses < self.cfg.skip_after
                    || i.is_multiple_of(skip_step(self.misses - self.cfg.skip_after, self.cfg.skip_max));
                if self.candidates(&self.states[j], i, start, search, &mut cands, &mut runs) {
                    self.misses = 0;
                } else {
                    self.misses += 1;
                }
                cands.retain(|c| c.back == 0 || self.costs[j - c.back] != INF);
                if let Some(c) = cands
                    .iter()
                    .filter(|c| c.len - c.back >= self.cfg.nice)
                    .max_by_key(|c| {
                        // Matches are cut at `nice`, so this mostly picks the cheapest source;
                        // taking the last of equals sent the cursor to arbitrary far copies.
                        let st = &self.states[j - c.back];
                        i64::try_from(c.len - c.back).unwrap_or(i64::MAX)
                            - Self::source_bits(st, st.canonical(c.src))
                    })
                {
                    let c = *c;
                    let st = self.states[j - c.back];
                    let src = st.canonical(c.src);
                    self.cands = cands;
                    self.runs = runs;
                    if c.back == 0
                        && let Some((skip, len)) = self.diagonal_detour(&st, i, c.len, src)
                    {
                        self.path_to(j);
                        self.path.extend(core::iter::repeat_n((None, 1), skip));
                        self.path.push((Some(Src::Rep(DIAGONAL)), len));
                        self.emit_path(start);
                        return i + skip + len;
                    }
                    return self.take(start, j, c);
                }
                #[cfg(ndelta_research)]
                stats::add(
                    21,
                    u32::try_from(cands.len()).unwrap_or(0) << crate::rc::PRICE_FRAC,
                );
                // After a dictionary word the state's run is open, so there is no copy to continue.
                let reach = if self.cfg.fast_prices() && self.links[j].src.is_some() {
                    self.relax_after_copy(&mut cands, j, limit)
                } else {
                    self.relax_copies(&cands, j, limit)
                };
                furthest = furthest.max(reach).max(self.relax_words(j, i, limit));
                self.note_good(j, &cands, &mut good);
            }
            j += 1;
        }
        self.cands = cands;
        self.runs = runs;
        self.path_to(end);
        self.emit_path(start);
        start + end
    }

    /// Has the parser's own index cover the base around node `j`'s diagonal, and around
    /// where `i` would be in the base if the edits so far kept the sizes in proportion.
    #[inline]
    fn touch_near(&mut self, j: usize, i: usize) {
        if let Some(near) = self.near.as_mut() {
            near.touch(self.base, self.states[j].diagonal_start());
            if let Some(p) = (i + self.offset + self.base.len()).checked_sub(self.full_len) {
                near.touch(self.base, p);
            }
        }
    }

    /// Keeps in `good` the candidate of at least `self.good` bytes among `cands`, found at
    /// node `j`, and the ones before, that reaches furthest for its source's cost.
    fn note_good(&self, j: usize, cands: &[Cand], good: &mut Option<(usize, Cand, i64)>) {
        if self.good == 0 {
            return;
        }
        for c in cands.iter().filter(|c| c.len - c.back >= self.good) {
            let st = &self.states[j - c.back];
            #[allow(clippy::cast_possible_wrap)]
            let score = (j - c.back + c.len) as i64 - Self::source_bits(st, st.canonical(c.src));
            if good.is_none_or(|(_, _, s)| score > s) {
                *good = Some((j, *c, score));
            }
        }
    }

    /// Ends the block that began at `start` with an approximate copy of `len` bytes along
    /// the diagonal of node `j`. Returns the position reached.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn take_approximate(&mut self, start: usize, j: usize, len: usize) -> usize {
        self.path_to(j);
        let st = self.states[j];
        let src = st.canonical(Src::Base(st.diagonal_start()));
        self.path.push((Some(src), len));
        self.inexact = true;
        self.emit_path(start);
        start + j + len
    }

    /// Ends the block that began at `start` with the copy `c` found at node `at`, extended
    /// as far as it matches. Returns the position reached.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn take(&mut self, start: usize, at: usize, c: Cand) -> usize {
        self.path_to(at - c.back);
        let st = self.states[at - c.back];
        let src = st.canonical(c.src);
        let from = start + at - c.back;
        let len = c.len + self.extend(&st, src, from + c.len, c.len);
        self.path.push((Some(src), len));
        self.emit_path(start);
        from + len
    }

    /// The length of the approximate copy along the diagonal of node `j`'s state from `i`,
    /// if it is at least `approx_min` long and not exact: the extension that maximizes
    /// `APPROXIMATE_RUN_SHARE`% matching bytes, cut before an exact stretch of
    /// `APPROXIMATE_RUN_EXACT` bytes (those the parse codes better as copies).
    fn approx_run(&mut self, j: usize, i: usize) -> Option<usize> {
        const PROBE: usize = 16;
        let st = &self.states[j];
        if (st.kind() == 0 || st.kind() == 5) && st.run() == 0 {
            return None;
        }
        let q = st.diagonal_start();
        let diagonal = q.wrapping_sub(i);
        if self.approx_checked.0 == diagonal && i < self.approx_checked.1 {
            return None;
        }
        let (new, base) = (self.new.get(i..)?, self.base.get(q..)?);
        let limit = new.len().min(base.len());
        if limit < self.approx_min {
            return None;
        }
        let same = new[..PROBE]
            .iter()
            .zip(&base[..PROBE])
            .filter(|(a, b)| a == b)
            .count();
        if same * 100 < PROBE * APPROXIMATE_RUN_SHARE {
            return None;
        }
        // Score: 100 per matching byte minus `APPROXIMATE_RUN_SHARE` per byte.
        #[allow(clippy::cast_possible_wrap)]
        let share = APPROXIMATE_RUN_SHARE as i64;
        let (mut score, mut best, mut best_len, mut k) = (0i64, 0i64, 0usize, 0usize);
        while k < limit {
            let run = match_len(&new[k..limit], &base[k..limit]);
            if run >= APPROXIMATE_RUN_EXACT && k > 0 {
                break;
            }
            #[allow(clippy::cast_possible_wrap)]
            {
                score += (100 - share) * run as i64;
            }
            k += run;
            if score > best {
                best = score;
                best_len = k;
            }
            if k >= limit {
                break;
            }
            score -= share;
            k += 1;
            if score < best - 100 * 64 {
                break;
            }
        }
        if best_len < self.approx_min || best_len == match_len(&new[..best_len], &base[..best_len])
        {
            self.approx_checked = (diagonal, i + k.max(1));
            return None;
        }
        Some(best_len)
    }

    /// In x86-64 code, the length of the run along the diagonal of node `j`'s state from `i`
    /// in which every differing byte lies in a reference field of the base or, in PE images,
    /// in an absolute pointer into the image or a 32-bit offset within its size (each kind all
    /// by the same step in a run), if at least
    /// `field_min` long and not exact: moved code whose references changed, one approximate
    /// copy whose fields the approximate coding mostly predicts.
    fn field_run(&mut self, j: usize, i: usize) -> Option<usize> {
        if self.field_min == 0 {
            return None;
        }
        let st = &self.states[j];
        if (st.kind() == 0 || st.kind() == 5) && st.run() == 0 {
            return None;
        }
        let q = st.diagonal_start();
        let diagonal = q.wrapping_sub(i);
        if self.approx_checked.0 == diagonal && i < self.approx_checked.1 {
            return None;
        }
        let (new, base) = (self.new.get(i..)?, self.base.get(q..)?);
        let limit = new.len().min(base.len());
        let (mut k, mut changed) = (0, 0);
        let pointer = |data: &[u8], at: usize| {
            data.get(at..at + 8)
                .map(|w| u64::from_le_bytes(w.try_into().unwrap_or([0; 8])))
                .filter(|v| (self.image.0..self.image.1).contains(v))
        };
        // All the pointers of a run moved alike (a table whose targets moved together).
        let mut moved = None;
        // Likewise 32-bit offsets into the image (RVAs, switch tables' relative entries).
        let offset = |data: &[u8], at: usize| {
            data.get(at..at + 4)
                .map(|w| i64::from(i32::from_le_bytes(w.try_into().unwrap_or([0; 4]))))
                .filter(|v| v.unsigned_abs() < self.image.1 - self.image.0)
        };
        let rva_runs = crate::tune::get("RVARUN", 1) == 1;
        let mut moved32 = None;
        while k < limit {
            k += match_len(&new[k..limit], &base[k..limit]);
            if k == limit {
                break;
            }
            if let Some(end) = crate::approx::field_end_in(self.base, (self.code, self.targets), q + k) {
                changed += 1;
                k = (end - q).min(limit);
                continue;
            }
            // An absolute pointer into the image (PE), changed with what it points to.
            let slot = (q + k) & !7;
            let step = (self.image.1 > 0 && slot >= q && slot + 8 - q <= limit)
                .then(|| Some(pointer(new, slot - q)?.wrapping_sub(pointer(self.base, slot)?)))
                .flatten();
            if let Some(step) = step
                && moved.is_none_or(|m| m == step)
            {
                moved = Some(step);
                changed += 1;
                k = slot + 8 - q;
                continue;
            }
            let slot = (q + k) & !3;
            let step = (rva_runs && self.image.1 > 0 && slot >= q && slot + 4 - q <= limit)
                .then(|| Some(offset(new, slot - q)? - offset(self.base, slot)?))
                .flatten();
            if let Some(step) = step
                && step != 0
                && moved32.is_none_or(|m| m == step)
            {
                moved32 = Some(step);
                changed += 1;
                k = slot + 4 - q;
                continue;
            }
            break;
        }
        if k < self.field_min || changed == 0 {
            self.approx_checked = (diagonal, i + k.max(1));
            return None;
        }
        Some(k)
    }

    /// Where position `i` is in a block the optimal parse cannot improve on literals, that block's
    /// end (hist rounds 47 and 54; research `NDT_STRETCH=0` turns it off): a block whose order-0
    /// entropy is that of random bytes ([`random_block_bits`]: its literals cannot be coded
    /// smaller, so the parse could only add copies) and in which no sampled position (every
    /// [`UNMATCHED_LEN`]th) starts an [`UNMATCHED_LEN`]-byte match in the base or in the new data
    /// before it (the target index: an archive member stored twice, a resource duplicated). By
    /// chance such a match is about one in 2^64 per position, so a hit is structure. With none, a
    /// match the samples miss is shorter than `2 * UNMATCHED_LEN - 1` = 15 bytes (a longer one
    /// covers a sample and the 8 bytes after it). Among random literals such a copy saves at most
    /// its length less its own entry and the break in the literal run (4-6 bytes for a far offset):
    /// under 10 bytes, and a random-looking block holds one only by structure that a longer match
    /// at a sample would show. Each block is judged once, when the parse first reaches it.
    #[allow(clippy::disallowed_methods)] // a bit a block of the new data: under a bit a byte
    fn dead_end(&mut self, i: usize) -> Option<usize> {
        let (step, size) = (self.dead.0, self.dead.1);
        if step == 0 {
            return None;
        }
        let b = i / size;
        if self.dead.2.len() <= b {
            self.dead.2.resize(b + 1, 0);
        }
        if self.dead.2[b] == 0 {
            let from = b * size;
            let block = self.new.get(from..from + size);
            let last = self.new.len().saturating_sub(UNMATCHED_LEN + step);
            let (new, base, index, targets) = (self.new, self.base, self.base_index, &self.target_index);
            let sample = crate::tune::get("STRETCHSTEP", UNMATCHED_LEN).max(1);
            // At levels 4 and 5 ([`Shared::stretch_high`]; research `NDT_STRETCHALL`), also the
            // indexes their parse searches, where the short buckets dropped what they hold: the
            // long base index at every position of the block (it holds every `long_stride`th base
            // position, so the parse finds a copy only where it reaches that alignment), the long
            // target index and the suffix array at the samples.
            let all = self.dead.3;
            let (long, long_target, sa, offset, cfg) = (self.long_index, self.long_target.as_ref(), self.sa, self.offset, self.cfg);
            let mut found = Vec::new();
            let mut matched = || {
                (from..(from + size).min(last)).step_by(sample).any(|i| {
                    let want = &new[i..i + UNMATCHED_LEN];
                    (0..step).any(|j| index.bucket(new, i + j).any(|p| p >= j && match_len(&base[p - j..], want) == UNMATCHED_LEN))
                        || targets.bucket(new, i).any(|q| q < i && match_len(&new[q..], want) == UNMATCHED_LEN)
                        || all
                            && (long.is_some_and(|l| {
                                (i..i + sample).filter(|&k| k + LONG_HASH_LEN <= new.len()).any(|k| {
                                    l.bucket_tagged(new, k).any(|p| match_len(&base[p..], &new[k..]) >= UNMATCHED_LEN)
                                })
                            }) || long_target.is_some_and(|t| {
                                i + LONG_TARGET_LEN <= new.len() && t.bucket(new, i).any(|q| q < i && match_len(&new[q..], want) == UNMATCHED_LEN)
                            }) || sa.is_some_and(|sa| {
                                found.clear();
                                sa.matches((base, new), i + offset, offset, (UNMATCHED_LEN, UNMATCHED_LEN), cfg.sa_side, cfg.sa_steps, &mut found);
                                found.iter().any(|&(p, len)| {
                                    len >= UNMATCHED_LEN && (p < base.len() || (p - base.len()).checked_sub(offset).is_some_and(|q| q < i))
                                })
                            }))
                })
            };
            let dead = block.is_some_and(|block| order0_bits(block) >= random_block_bits(size)) && !matched();
            self.dead.2[b] = if dead { 1 } else { 2 };
        }
        (self.dead.2[b] == 1).then(|| ((b + 1) * size).min(self.new.len()))
    }

    /// Codes `new[i..end]` as literals without a search, still indexed for the data after it.
    fn literals_through(&mut self, i: usize, end: usize) {
        for p in i..end {
            self.target_index.insert(self.new, p);
            if let Some(t) = self.long_target.as_mut() {
                t.insert(self.new, p);
            }
            self.code_literal(p);
            self.record_literal();
        }
    }

    /// Notes one literal in the operation record, merging runs.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn record_literal(&mut self) {
        match self.ops.last_mut() {
            Some((None, run)) => *run += 1,
            _ => self.ops.push((None, 1)),
        }
    }

    /// Starts loading the index buckets the candidate search will read `PREFETCH_AHEAD`
    /// positions after `i`: on large inputs the parse waited for them.
    #[inline]
    fn prefetch(&self, i: usize) {
        let at = i + PREFETCH_AHEAD;
        if at + LONG_HASH_LEN <= self.new.len() {
            self.base_index.prefetch(self.new, at);
            self.target_index.prefetch(self.new, at);
            if let Some(long) = self.long_index {
                long.prefetch(self.new, at);
            }
            if let Some(t) = self.long_target.as_ref() {
                t.prefetch(self.new, at);
            }
            if let Some(sa) = self.sa {
                sa.prefetch(at + self.offset);
            }
        }
    }

    /// The coder state at node `j`, derived from its best predecessor.
    ///
    /// The state is updated where it is stored and read from there: copying it right after
    /// the update made the copy wait for the update's narrow stores.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's state of one block, at most `WINDOW` positions
    fn push_state(&mut self, j: usize) {
        if j == 0 {
            self.states.push(self.st);
            return;
        }
        let link = self.links[j];
        self.states.push(self.states[link.from as usize]);
        if let Some(st) = self.states.last_mut() {
            match link.src {
                Some(src) => st.apply(src, link.len as usize),
                None => st.push_literal(),
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: the parse's state of one block, at most `WINDOW` positions
    fn relax_literal(&mut self, j: usize, i: usize) {
        if self.costs.len() < j + 2 {
            self.costs.push(INF);
            self.links.push(UNLINKED);
        }
        // No price is negative: a node already reached as cheaply needs no pricing.
        if self.costs[j] >= self.costs[j + 1] {
            return;
        }
        let price = if let Some(c) = self.coder.as_deref_mut() {
            let st = &self.states[j];
            let ctx = Self::literal_context(&c.model, self.new, i);
            c.model.prepare_literal(ctx);
            let matched = st.match_byte(self.base, &self.new[..i]);
            c.model.literal_price(st, ctx, self.new[i], matched)
        } else {
            let ctx = crate::codec::lit_context(self.new, i);
            if self.dict {
                crate::fast::prices().word_literal(ctx, self.new[i])
            } else {
                crate::fast::prices().literal(ctx, self.new[i])
            }
        };
        let cost = self.costs[j] + price;
        if cost < self.costs[j + 1] {
            self.costs[j + 1] = cost;
            self.links[j + 1] = Link {
                from: j as u32,
                len: 1,
                src: None,
            };
        }
    }

    /// Which of the candidates `cands` at node `j` continues the copy that reached it, where
    /// relaxing it cannot lower any cost: under the static prices that copy's own offer of
    /// each length up to `all_lengths` costs less than reaching `j` and going on from there
    /// ([`crate::fast::CONTINUED_MAX`]), and its match ended where the continuation's ends (a
    /// match cut at `nice` is taken at once). About a fifth of the candidates of statically
    /// priced text parses (tuning text, light and heavy edits).
    fn continuation(&self, j: usize, cands: &[Cand], limit: usize) -> Option<usize> {
        let link = self.links[j];
        let src = self.states[j].continuation()?;
        let room = self.cfg.all_lengths.min(crate::fast::CONTINUED_MAX).saturating_sub(link.len as usize);
        let k = cands
            .iter()
            .position(|c| c.back == 0 && c.src == src && c.len.min(limit - j) <= room)?;
        #[cfg(debug_assertions)]
        {
            let p = crate::fast::prices();
            let head = self.costs[j] + self.op_cost + p.head(&self.states[j], src);
            for l in 1..=cands[k].len.min(limit - j) {
                let price = crate::fast::Prices::length_in(p.lengths_for(src), l);
                debug_assert!(head + price >= self.costs[j + l], "continuation at {j} would pay");
            }
        }
        Some(k)
    }

    /// [`Parser::relax_copies`] at a node a copy reached, in a parse priced with the static
    /// tables: without the candidate that continues the copy ([`Parser::continuation`]), which
    /// stays in place in `cands`.
    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // encoder: the candidates of one position, a few
    fn relax_after_copy(&mut self, cands: &mut Vec<Cand>, j: usize, limit: usize) -> usize {
        let Some(k) = self.continuation(j, cands, limit) else {
            return self.relax_copies(cands, j, limit);
        };
        let c = cands.remove(k);
        let reach = self.relax_copies(cands, j, limit);
        cands.insert(k, c);
        reach
    }

    /// Offers every useful length of the copy candidates `cands`, found at node `j`, to the
    /// nodes they reach. Returns the furthest node reached.
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: the parse's state of one block, at most `WINDOW` positions
    fn relax_copies(&mut self, cands: &[Cand], j: usize, limit: usize) -> usize {
        let mut furthest = 0;
        let mut model = self.coder.as_deref_mut().map(|c| &mut c.model);
        let fast = model.is_none().then(crate::fast::prices);
        let all = self.cfg.all_lengths;
        // Most candidates start at node `j`: the prices they share are found once.
        let mut kinds: Option<(usize, crate::codec::KindPrices)> = None;
        for &c in cands {
            let from = j - c.back;
            let len = c.len.min(limit - from);
            let origin_st = &self.states[from];
            let lo = origin_st.min_len(c.src);
            if len < lo {
                furthest = furthest.max(from);
                continue;
            }
            furthest = furthest.max(from + len);
            if self.costs.len() < from + len + 1 {
                self.costs.resize(from + len + 1, INF);
                self.links.resize(from + len + 1, UNLINKED);
            }
            let src = origin_st.canonical(c.src);
            let (first, last) = (lo.max(c.back + 1), len.min(all));
            let link = Link {
                from: from as u32,
                len: 0,
                src: Some(src),
            };
            let costs = &mut self.costs[from..=from + len];
            let links = &mut self.links[from..=from + len];
            let head = costs[0] + self.op_cost;
            if let Some(p) = fast {
                let head = head + p.head(origin_st, src);
                let table = p.lengths_for(src);
                let rowed = last.min(LEN_ROW - 1);
                if first <= rowed {
                    let row = &fast_length_rows()[kind_index(src)][first..=rowed];
                    offer_row(costs, links, first, head, row, link);
                }
                for l in first.max(rowed + 1)..=last {
                    offer(
                        costs,
                        links,
                        l,
                        head + crate::fast::Prices::length_in(table, l),
                        link,
                    );
                }
                if len > last {
                    let price = crate::fast::Prices::length_in(table, len);
                    offer(costs, links, len, head + price, link);
                }
            } else if let Some(model) = model.as_deref_mut() {
                let at = self.block_start + from;
                let shared = match kinds {
                    Some((node, k)) if node == from => k,
                    _ => {
                        let k = model.kind_prices(origin_st, crate::codec::lit_pair(self.new, at));
                        kinds = Some((from, k));
                        k
                    }
                };
                let (coder, min) = Model::len_coder(origin_st, src);
                let rowed = last.min(min + LEN_ROW - 1);
                if first <= rowed {
                    model.len_prices(coder, rowed + 1 - min);
                }
                let model = &*model;
                let row = if first <= rowed { &model.len_prices_made(coder, rowed + 1 - min)[first - min..] } else { &[] };
                // Where the flags of the copy's kind alone, with each length's price, cost no
                // less than every node it reaches has, the source's own price changes nothing:
                // on executables about half the candidates (99% of the first repeat's).
                let lowers = |head: u32| {
                    lowers_row(costs, first, head, row)
                        || (first.max(rowed + 1)..=last).any(|l| head + model.coded_len_price(coder, l - min) < costs[l])
                        || (len > last && head + model.coded_len_price(coder, len - min) < costs[len])
                };
                if !lowers(head + shared.floor(src)) {
                    debug_assert!(
                        !lowers(head + model.src_price_after(&shared, origin_st, src, (self.base, &self.new[..at]))),
                        "copy floor above its price at {from}"
                    );
                    continue;
                }
                let head = head + model.src_price_after(&shared, origin_st, src, (self.base, &self.new[..at]));
                if first <= rowed {
                    offer_row(costs, links, first, head, row, link);
                }
                for l in first.max(rowed + 1)..=last {
                    let price = model.coded_len_price(coder, l - min);
                    offer(costs, links, l, head + price, link);
                }
                if len > last {
                    let price = model.coded_len_price(coder, len - min);
                    offer(costs, links, len, head + price, link);
                }
            }
        }
        furthest
    }

    /// Offers the dictionary words that start at node `j` (new position `i`), in each of
    /// their forms. Returns the furthest node reached.
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: the parse's state of one block, at most `WINDOW` positions
    fn relax_words(&mut self, j: usize, i: usize, limit: usize) -> usize {
        if !self.dict {
            return 0;
        }
        let starts = crate::dict::starts_word(self.new, i)
            || self.cfg.word_parts && {
                let (before, byte) = (self.new[i - 1], self.new[i]);
                before == b'_'
                    || before.is_ascii_lowercase() && byte.is_ascii_uppercase()
                    || before.is_ascii_uppercase() && byte.is_ascii_uppercase()
                        && self.new.get(i + 1).is_some_and(u8::is_ascii_lowercase)
            };
        if !starts {
            return 0;
        }
        let mut found = core::mem::take(&mut self.words);
        found.clear();
        crate::dict::find(self.new, i, |rank, form, len| found.push((rank, form, len)));
        let mut furthest = 0;
        let ctx = crate::codec::lit_pair(self.new, i);
        let fast = self.cfg.fast_prices().then(|| crate::fast::word_prices(crate::codec::lit_context(self.new, i)));
        for &(rank, form, len) in &found {
            if j + len > limit {
                continue;
            }
            if self.costs.len() < j + len + 1 {
                self.costs.resize(j + len + 1, INF);
                self.links.resize(j + len + 1, UNLINKED);
            }
            let price = match (fast, self.coder.as_deref()) {
                (Some(p), _) => p.price(form, rank),
                (None, Some(c)) => self.op_cost + c.model.word_price(&self.states[j], ctx, rank, form),
                (None, None) => continue,
            };
            let link = Link { from: j as u32, len: 0, src: Some(crate::codec::word_src(rank, form)) };
            let cost = self.costs[j] + price;
            offer(&mut self.costs[j..], &mut self.links[j..], len, cost, link);
            furthest = furthest.max(j + len);
        }
        self.words = found;
        furthest
    }

    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn path_to(&mut self, end: usize) {
        self.path.clear();
        let mut j = end;
        while j > 0 {
            let link = self.links[j];
            self.path.push((link.src, link.len as usize));
            j = link.from as usize;
        }
        self.path.reverse();
    }

    #[inline(never)]
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn emit_path(&mut self, start: usize) {
        let mut i = start;
        for k in 0..self.path.len() {
            let (src, len) = self.path[k];
            match src {
                None => {
                    #[cfg(ndelta_research)]
                    stats::literal_byte(self.new[i]);
                    #[cfg(ndelta_research)]
                    if let Some(c) = self.coder.as_deref_mut() {
                        let matched = self.st.match_byte(self.base, &self.new[..i]);
                        let ctx = Self::literal_context(&c.model, self.new, i);
                        let total = c.model.literal_price(&self.st, ctx, self.new[i], matched);
                        stats::add(0, total);
                        stats::add(2, c.model.literal_flag_price(&self.st));
                        stats::add(3, u32::from(matched.is_some()) << crate::rc::PRICE_FRAC);
                        stats::add(1, 1 << crate::rc::PRICE_FRAC);
                    }
                    #[cfg(ndelta_research)]
                    if crate::sync::env("NDTRACE") {
                        eprintln!("{i} lit {:?}", self.new[i] as char);
                    }
                    self.code_literal(i);
                    self.record_literal();
                }
                Some(src) => {
                    debug_assert!(
                        (self.inexact && k + 1 == self.path.len())
                            || if let Src::Target(d) = src {
                                d >= crate::codec::WORD_MARK || self.new[i - d..i - d + len] == self.new[i..i + len]
                            } else {
                                let o = self.st.base_offset(src).unwrap_or(usize::MAX);
                                self.base.get(o..o.saturating_add(len))
                                    == Some(&self.new[i..i + len])
                            },
                        "bad copy at {i}: {src:?} len {len} reps {:?}",
                        self.st.reps
                    );
                    // Nothing after the last copy looks into the target indexes.
                    let edge = if i + len == self.new.len() {
                        0
                    } else if matches!(src, Src::Target(_)) {
                        self.cfg.target_edge
                    } else {
                        self.cfg.base_copy_edge
                    };
                    let head = i + 1..(i + 1).saturating_add(edge).min(i + len);
                    let tail = (i + 1)
                        .max((i + len).saturating_sub(edge))
                        .max(i + 1 + edge)..i + len;
                    for range in [(head.start, head.end), (tail.start, tail.end)] {
                        insert_path_range(&mut self.target_index, self.new, range);
                        if let Some(t) = self.long_target.as_mut() {
                            insert_path_range(t, self.new, range);
                        }
                    }
                    // A dictionary word's source is no distance (`WORD_MARK + rank * 16 + form`):
                    // its price is the word's, not a copy's, and stays out of the copy statistics.
                    #[cfg(ndelta_research)]
                    if let Some(c) = self.coder.as_deref().filter(|_| crate::codec::word_ref(src).is_none()) {
                        let parts = c.model.copy_price_parts(&self.st, src, len, (self.base, &self.new[..i]));
                        let kind = match src {
                            Src::Rep(0) => 1,
                            Src::Rep(_) => 2,
                            Src::Base(_) => 3,
                            Src::Target(_) => 4,
                        };
                        stats::add(kind * 3 + 2, parts[0]);
                        stats::add(kind * 3 + 3, parts[1]);
                        stats::add(kind * 3 + 4, parts[2]);
                        stats::add(24 + kind, 1 << crate::rc::PRICE_FRAC);
                    }
                    #[cfg(ndelta_research)]
                    if crate::sync::env("NDTRACE") {
                        eprintln!("{i} copy {src:?} len {len} reps {:?}", self.st.reps);
                    }
                    self.code_copy(i, src, len);
                    self.ops.push((Some(src), len));
                }
            }
            i += len;
        }
    }

    /// Codes the literal at `i` if the parse codes as it goes, else only moves the state on.
    fn code_literal(&mut self, i: usize) {
        if let Some(c) = self.coder.as_deref_mut() {
            let ctx = Self::literal_context(&c.model, self.new, i);
            let matched = self.st.match_byte(self.base, &self.new[..i]);
            c.model.encode_literal(&mut c.enc, &mut self.st, ctx, self.new[i], matched);
        } else {
            self.st.push_literal();
        }
    }

    /// Codes the copy of `len` bytes from `src` at `i` as [`Parser::code_literal`] does
    /// literals.
    fn code_copy(&mut self, i: usize, src: Src, len: usize) {
        if let Some(c) = self.coder.as_deref_mut() {
            let ctx = crate::codec::lit_pair(self.new, i);
            c.model.encode_copy(&mut c.enc, &mut self.st, (src, len), ctx, (self.base, &self.new[..i]));
        } else {
            self.st.apply(src, len);
        }
    }

    /// A cheaper way past a long copy from far away: a few literals, then the diagonal again,
    /// reaching at least as far. Changed fields (dates, checksums) in otherwise aligned data
    /// otherwise send the parse to some other place that happens to match, and back.
    fn diagonal_detour(
        &self,
        st: &State,
        i: usize,
        reach: usize,
        far: Src,
    ) -> Option<(usize, usize)> {
        if !matches!(far, Src::Base(_)) {
            return None;
        }
        // Leaving and coming back both cost about the far source's bits.
        let budget = 2 * Self::source_bits(st, far);
        (1..=DETOUR_LITERALS).find_map(|skip| {
            let at = i + skip;
            let len = self
                .base
                .get(st.diagonal_start() + skip..)
                .zip(self.new.get(at..))
                .map_or(0, |(b, n)| match_len(b, n));
            #[allow(clippy::cast_possible_wrap)]
            let cost = 8 * skip as i64 + Self::source_bits(st, Src::Rep(1));
            (skip + len >= reach && cost < budget).then_some((skip, len))
        })
    }

    /// Rough cost in bits of naming a copy source, for the greedy parser.
    pub(super) fn source_bits(st: &State, src: Src) -> i64 {
        let log = |x: usize| i64::from(usize::BITS - x.leading_zeros());
        match src {
            Src::Rep(0) => 3,
            Src::Rep(_) => 7,
            Src::Base(offset) => 10 + log(offset.abs_diff(st.reps[0])),
            Src::Target(dist) => 9 + log(dist),
        }
    }

    /// [`Parser::best_greedy`] with this level's prices.
    fn best_greedy_priced(&self, i: usize, pending: usize, search: bool, anchor: Option<usize>, bar: i64, skipped: usize) -> Option<(i64, Cand)> {
        if self.cfg.raw_prices {
            self.best_greedy::<true>(i, pending, search, anchor, bar, skipped)
        } else {
            self.best_greedy::<false>(i, pending, search, anchor, bar, skipped)
        }
    }

    /// The best-scoring copy at `i` by the greedy parser's estimate if it scores at least
    /// `bar`, with the literals from `pending` on: score and candidate. For the lazy step,
    /// `skipped` positions before `i` were passed over: a copy extended back over them scores
    /// [`LAZY_MARGIN`] more for each it covers, the literal it saves. The indexes are looked
    /// into only with `search`, and not when a repeat already matches `REP_ENOUGH` bytes.
    ///
    /// Candidates below `bar` are dropped before they are extended back or scored in full:
    /// the pick is the same whenever it reaches `bar` (the last of the highest scores either
    /// way), and the caller asks only whether it does. The early drops are upper bounds of the
    /// score at both prices (raw: for matches under 1 KiB; `nice` is 64 at the greedy levels)
    /// without what covering skipped positions adds: a look-ahead candidate reaches the bar by
    /// its bytes first (counting that too extended many more back, +5% of level 1's encode on
    /// heavy text for a tenth of the gain).
    #[inline(never)]
    fn best_greedy<const RAW: bool>(
        &self,
        i: usize,
        pending: usize,
        search: bool,
        anchor: Option<usize>,
        bar: i64,
        skipped: usize,
    ) -> Option<(i64, Cand)> {
        let (base, new) = (self.base, self.new);
        let mut st = self.st;
        if i > pending {
            st.push_literals(i - pending);
        }
        let limit = self.cfg.nice.min(new.len() - i);
        let diagonal = st.diagonal();
        let mut pick = Pick::<RAW> {
            base,
            new,
            i,
            here: read_u64(new, i),
            limit,
            room: i - pending,
            st: &st,
            anchor,
            returns: self.returns,
            ease: if skipped > 0 { LAZY_MARGIN } else { 0 },
            skipped,
            score: bar,
            best: Cand {
                src: Src::Rep(0),
                len: 0,
                back: 0,
            },
            longest: 0,
        };
        for k in 0..REPS {
            let p = st.reps[k];
            if p < base.len() && !st.reps[..k].contains(&p) {
                let len = word_match(base, p, new, i, pick.here, limit);
                if len > 0 {
                    pick.offer(Src::Rep(k), len, 0);
                }
            }
        }
        if let Some(p) = diagonal
            && p < base.len()
            && !st.reps.contains(&p)
        {
            let len = word_match(base, p, new, i, pick.here, limit);
            if len > 0 {
                pick.offer(Src::Rep(DIAGONAL), len, 0);
            }
        }
        let dist = st.target_dist();
        if dist != 0 && dist <= i {
            pick.target_at(dist, st.min_len(Src::Target(dist)));
        }
        if let Some(p) = st.repeat_delta() {
            pick.base_at(p);
        }
        // The lazy search looks at the next position at once: its buckets start loading now.
        if search && i + 9 <= new.len() {
            self.base_index.prefetch(new, i + 1);
            self.target_index.prefetch(new, i + 1);
            if let Some(near) = &self.near {
                near.index.prefetch(new, i + 1);
            }
        }
        if search && pick.longest < REP_ENOUGH {
            if limit >= BASE_HASH_LEN {
                for p in self.base_index.untagged_bucket_of(pick.here) {
                    pick.base_candidate(p);
                }
                if let Some(near) = &self.near {
                    for p in near.index.untagged_bucket_of(pick.here) {
                        pick.base_candidate(p);
                    }
                }
            }
            if limit > MIN_TARGET_COPY {
                for p in self.target_index.untagged_bucket_of(pick.here) {
                    if p < i {
                        pick.target_candidate(p);
                    }
                }
            }
        }
        if let Some(p) = anchor
            && p < base.len()
            && !st.reps.contains(&p)
            && diagonal != Some(p)
        {
            let len = word_match(base, p, new, i, pick.here, limit);
            if len >= MIN_BASE_COPY {
                pick.offer(Src::Base(p), len, 0);
            }
        }
        (pick.best.len > 0).then_some((pick.score, pick.best))
    }

    /// Moves `anchor` (base position, output position) to the end of a long base copy `src` of
    /// `len` bytes at `from`; with raw prices, counts in [`Parser::returns`] where a short detour
    /// away from it (`away`) ends.
    fn follow_anchor(&mut self, anchor: &mut Option<(usize, usize)>, away: &mut bool, src: Src, from: usize, len: usize) {
        let Some(o) = self.st.base_offset(src) else {
            return;
        };
        if self.cfg.raw_prices
            && let Some((b, a)) = *anchor
        {
            let near = o.abs_diff(b + (from - a)) <= ANCHOR_NEAR;
            if *away && (near || len >= ANCHOR_LEN) {
                self.returns = (self.returns.0 + u32::from(near), self.returns.1 + 1);
            }
            *away = !near && len < ANCHOR_LEN;
        }
        if len >= ANCHOR_LEN {
            *anchor = Some((o + len, from + len));
        }
    }

    /// One pass, taking the best-looking match at each position: the fast levels. Each
    /// position is looked up in the target index before it is added to it.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn greedy(&mut self) {
        let n = self.new.len();
        // The least score of a copy worth taking. Raw prices are whole bytes: a copy is taken
        // where it saves at least one.
        let least = if self.cfg.raw_prices { 8 } else { 9 };
        let mut pending = self.begin;
        // Base position aligned with output position, through the last long base copy.
        let mut anchor: Option<(usize, usize)> = None;
        // Whether the last base copy was a short one away from the anchored alignment.
        let mut away = false;
        // Look-ahead results at positions after the current one, for when the parse moves on
        // to them without emitting anything.
        let mut ahead: [(usize, Option<(i64, Cand)>); 2] = [(usize::MAX, None); 2];
        // The positions up to which the target index is filled.
        let mut indexed = self.begin;
        let mut i = self.begin;
        // Literals in the operations so far, for giving up.
        let mut literals = 0;
        while i < n {
            if let Some(flag) = self.abandon
                && (self.ops.len() > ABANDON_OPS || literals + (i - pending) > ABANDON_LITERALS)
            {
                flag.store(true, core::sync::atomic::Ordering::Relaxed);
                break;
            }
            let search = self.misses < self.cfg.skip_after
                || i.is_multiple_of(skip_step(self.misses - self.cfg.skip_after, self.cfg.skip_max));
            let aligned = anchor.map(|(b, o)| b + (i - o));
            if search && let Some(near) = self.near.as_mut() {
                near.touch(self.base, self.st.diagonal_start() + (i - pending));
                if let Some(a) = aligned {
                    near.touch(self.base, a);
                }
            }
            // Looked-ahead results were found with a search, which is on again at once.
            // Each is asked for with the score that would change the parse: a looked-ahead
            // result is used again only where it reached its bar, and then it is the full pick.
            let at = |parser: &Self, ahead: &[(usize, Option<(i64, Cand)>)], j: usize, bar: i64| match ahead
                .iter()
                .find(|a| a.0 == j)
            {
                Some(&(_, found)) if search => found,
                _ => parser.best_greedy_priced(j, pending, search, aligned.map(|p| p + (j - i)), bar, j - i),
            };
            // A looked-ahead pick is kept scored as at its own position, where the parse may
            // move.
            #[allow(clippy::cast_possible_wrap)]
            let own = |found: Option<(i64, Cand)>, k: usize| found.map(|(s, c)| (s - LAZY_MARGIN * c.back.min(k) as i64, c));
            let found = at(self, &ahead, i, least);
            if indexed <= i {
                self.target_index.insert(self.new, i);
                indexed = i + 1;
            }
            let Some((score, c)) = found else {
                self.misses += 1;
                i += 1;
                continue;
            };
            if self.cfg.lazy && c.len < self.cfg.nice && i + 1 < n {
                let next = at(self, &ahead, i + 1, score + LAZY_MARGIN + 1);
                let kept = if search { i + 1 } else { usize::MAX };
                ahead = [(kept, own(next, 1)), (usize::MAX, None)];
                if next.is_some_and(|(next_score, _)| next_score > score + LAZY_MARGIN) {
                    self.misses = 0;
                    i += 1;
                    continue;
                }
                // And two positions ahead, as zstd's lazy2 does.
                if i + 2 < n {
                    if indexed <= i + 1 {
                        self.target_index.insert(self.new, i + 1);
                        indexed = i + 2;
                    }
                    let after = at(self, &ahead, i + 2, score + 2 * LAZY_MARGIN + 1);
                    if search {
                        ahead[1] = (i + 2, own(after, 2));
                    }
                    if after.is_some_and(|(s2, _)| s2 > score + 2 * LAZY_MARGIN) {
                        self.misses = 0;
                        i += 2;
                        continue;
                    }
                }
            }
            self.misses = 0;
            ahead = [(usize::MAX, None); 2];
            let from = i - c.back;
            if from > pending {
                self.ops.push((None, from - pending));
                self.st.push_literals(from - pending);
                literals += from - pending;
            }
            let src = self.st.canonical(c.src);
            let len = c.len + self.extend(&self.st.clone(), src, from + c.len, c.len);
            self.follow_anchor(&mut anchor, &mut away, src, from, len);
            self.st.apply(src, len);
            self.ops.push((Some(src), len));
            let edge = self.cfg.target_edge;
            let tail = (from + len).saturating_sub(edge).max(from + 1 + edge);
            let head = indexed.max(i + 1);
            for range in [(head, (from + len).min(head.saturating_add(edge))), (tail.max(head), from + len)] {
                insert_range(&mut self.target_index, self.new, range);
            }
            i = from + len;
            pending = i;
        }
        if n > pending {
            self.ops.push((None, n - pending));
            self.st.push_literals(n - pending);
        }
    }

    /// Scores a copy from `raw` of `len` bytes, `back` of them taken from the `run` literals
    /// before it, for [`Parser::scan`], and keeps it in `best` if it scores higher.
    #[inline(always)]
    fn scan_consider(&self, best: &mut Found, run: usize, raw: Src, back: usize, len: usize) {
        let st = &self.st;
        let src = match raw {
            Src::Base(offset) => match st.reps.iter().position(|&r| r == offset) {
                Some(k) => Src::Rep(k),
                None if run > back && offset + back == st.diagonal_start() + run => {
                    Src::Rep(DIAGONAL)
                }
                None => raw,
            },
            Src::Target(_) | Src::Rep(_) => raw,
        };
        if len < st.min_len(src) {
            return;
        }
        let len_bits = 2 * i64::from(usize::BITS - len.leading_zeros());
        let bits = Self::source_bits(st, src);
        // Leaving the alignment for a new one costs coming back too.
        let leave = if matches!(src, Src::Base(_)) { bits } else { 0 };
        #[allow(clippy::cast_possible_wrap)]
        let score = 8 * len as i64 - bits - len_bits - leave;
        if score > 8 && best.is_none_or(|b| score > b.0) {
            *best = Some((score, raw, back, len));
        }
    }

    /// The best copy [`Parser::scan`] finds at `i` without a search, after the literals from
    /// `pending` on: along the last copy's diagonal or at the last target distance.
    fn scan_cheap(&self, i: usize, pending: usize) -> Found {
        let (base, new) = (self.base, self.new);
        let run = i - pending;
        let here = read_u64(new, i);
        let diag = self.st.diagonal_start() + run;
        let mut best = None;
        if diag < base.len() {
            let len = word_match(base, diag, new, i, here, new.len() - i);
            self.scan_consider(&mut best, run, Src::Base(diag), 0, len);
        }
        let dist = self.st.target_dist();
        if dist != 0 && dist <= i {
            let len = word_match(new, i - dist, new, i, here, new.len() - i);
            self.scan_consider(&mut best, run, Src::Target(dist), 0, len);
        }
        best
    }

    /// `best` or a better copy from the indexes at `i`, each match grown back into the
    /// literals from `pending` on.
    fn scan_search(&self, i: usize, pending: usize, best: Found) -> Found {
        let new = self.new;
        let run = i - pending;
        let here = read_u64(new, i);
        let mut best = best;
        for p in self.target_index.untagged_bucket_of(here) {
            if p < i {
                let len = word_match(new, p, new, i, here, new.len() - i);
                if len >= MIN_TARGET_COPY {
                    let k = run.min(p);
                    let back = common_suffix(&new[p - k..p], &new[i - k..i]);
                    self.scan_consider(&mut best, run, Src::Target(i - p), back, len + back);
                }
            }
        }
        // Only candidates that start with the same `BASE_HASH_LEN` bytes are taken.
        self.scan_base_search(self.base_index, (i, pending, here), &mut best);
        if let Some(near) = &self.near {
            self.scan_base_search(&near.index, (i, pending, here), &mut best);
        }
        best
    }

    /// Offers one base index's candidates to the scan, in bucket order.
    #[inline(always)]
    fn scan_base_search(&self, index: &BaseIndex, (i, pending, here): (usize, usize, u64), best: &mut Found) {
        let (base, new) = (self.base, self.new);
        let run = i - pending;
        for p in index.tagged_bucket_of(here) {
            let len = word_match(base, p, new, i, here, new.len() - i);
            if len >= BASE_HASH_LEN {
                let k = run.min(p);
                let back = common_suffix(&base[p - k..p], &new[i - k..i]);
                self.scan_consider(best, run, Src::Base(p - back), back, len + back);
            }
        }
    }

    /// Takes the copy `found` at `i` after the literals from `pending` on; returns where the
    /// parse goes on.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn scan_take(
        &mut self,
        pending: usize,
        i: usize,
        (_, src, back, len): (i64, Src, usize, usize),
    ) -> usize {
        let new = self.new;
        let from = i - back;
        if from > pending {
            self.ops.push((None, from - pending));
            self.st.push_literals(from - pending);
        }
        let mut len = len;
        if self.cfg.follow > 0
            && let Src::Base(offset) = src
        {
            let more = self.approximate_extension(offset + len, from + len);
            let (q, i) = (offset + len, from + len);
            self.followed |= self.base[q..q + more] != self.new[i..i + more];
            len += more;
        }
        let src = self.st.canonical(src);
        self.st.apply(src, len);
        self.ops.push((Some(src), len));
        let edge = SCAN_TARGET_EDGE;
        let tail = (from + len).saturating_sub(edge).max(from + 1 + edge);
        for p in (from + 1..from + len).take(edge).chain(tail..from + len) {
            self.target_index.insert(new, p);
        }
        from + len
    }

    /// How far a base copy ending at base position `q` and new position `i` goes on as an
    /// approximate copy: while blocks of `FOLLOW_BLOCK` bytes along its diagonal match in at
    /// least `follow` places, not all of them zero bytes, up to the last matching byte.
    fn approximate_extension(&self, q: usize, i: usize) -> usize {
        let (base, new) = (self.base, self.new);
        let mut r = 0;
        while i + r + FOLLOW_BLOCK <= new.len()
            && q + r + FOLLOW_BLOCK <= base.len()
            && FOLLOW_BLOCK
                - differing_bytes(
                    &base[q + r..q + r + FOLLOW_BLOCK],
                    &new[i + r..i + r + FOLLOW_BLOCK],
                )
                >= self.cfg.follow
            // Zero bytes alone (the high bytes of pointers) match along wrong diagonals too.
            && base[q + r..q + r + FOLLOW_BLOCK]
                .iter()
                .zip(&new[i + r..i + r + FOLLOW_BLOCK])
                .any(|(&a, &b)| a == b && a != 0)
        {
            r += FOLLOW_BLOCK;
        }
        while r > 0 && base[q + r - 1] != new[i + r - 1] {
            r -= 1;
        }
        r
    }

    /// The fastest parse, for binary data. At each position it tries the diagonal of the last
    /// copy and the last target distance; a match there is taken at once. Where none matches
    /// but the diagonal resumes within a few bytes (a changed field), the byte is a literal.
    /// Otherwise one look into each index finds the best-scoring match, taken unless the next
    /// positions offer a clearly better one. Unmatched stretches are crossed in growing steps.
    #[allow(clippy::disallowed_methods)] // encoder: the parse's operations, at most one a byte of one stream (`crate::stream_held`)
    fn scan(&mut self) {
        let new = self.new;
        let n = new.len();
        let mut pending = 0;
        let mut i = 0;
        // The search at the next position after the literals from the same position on, made
        // while looking ahead.
        let mut carried: Option<(usize, usize, Found)> = None;
        'outer: while i + 8 <= n {
            if i + 16 <= n {
                for k in 1..=2 {
                    self.base_index.prefetch(new, i + k);
                    self.target_index.prefetch(new, i + k);
                }
            }
            let found = match carried.take() {
                Some((at, from, found)) if at == i && from == pending => found,
                _ => {
                    let cheap = self.scan_cheap(i, pending);
                    if let Some(c) = cheap
                        && c.3 >= SCAN_EARLY
                    {
                        i = self.scan_take(pending, i, c);
                        pending = i;
                        continue;
                    }
                    let diag = self.st.diagonal_start() + (i - pending);
                    if cheap.is_none()
                        && (1..=SCAN_RESUME).any(|k| {
                            i + k + 8 <= n
                                && diag + k + 8 <= self.base.len()
                                && read_u64(self.base, diag + k) == read_u64(new, i + k)
                        })
                    {
                        i += 1;
                        continue;
                    }
                    if let Some(near) = self.near.as_mut() {
                        near.touch(self.base, diag);
                    }
                    self.scan_search(i, pending, cheap)
                }
            };
            self.target_index.insert(new, i);
            let Some(found) = found else {
                let run = i - pending;
                i += skip_step(run.saturating_sub(self.cfg.skip_after), self.cfg.skip_max);
                continue;
            };
            if found.3 < self.cfg.nice {
                for k in 1..=SCAN_LAZY {
                    if i + k + 8 > n {
                        break;
                    }
                    let mut next = self.scan_cheap(i + k, pending);
                    if k <= SCAN_LAZY_SEARCH {
                        next = self.scan_search(i + k, pending, next);
                        if k == 1 {
                            carried = Some((i + 1, pending, next));
                        }
                    }
                    #[allow(clippy::cast_possible_wrap)]
                    if next.is_some_and(|(s, ..)| s > found.0 + LAZY_MARGIN * k as i64) {
                        i += 1;
                        continue 'outer;
                    }
                }
            }
            i = self.scan_take(pending, i, found);
            pending = i;
        }
        if n > pending {
            self.ops.push((None, n - pending));
            self.st.push_literals(n - pending);
        }
    }

    /// Gives the model of the parse, which is done, back to the lent models ([`lending`]).
    pub(super) fn give_model(&mut self) {
        if let Some(c) = self.coder.as_deref_mut()
            && lent()
        {
            give_lit(c.model.take_lit());
        }
    }

    pub(super) fn run(&mut self) {
        if self.cfg.scan {
            self.scan();
            return;
        }
        if self.cfg.greedy {
            self.greedy();
            return;
        }
        let mut i = self.begin;
        while i < self.new.len() {
            #[cfg(ndelta_research)]
            stats::add(22, 1 << crate::rc::PRICE_FRAC);
            if let Some(flag) = self.abandon {
                let literals: usize =
                    self.ops.iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
                if self.ops.len() > OPTIMAL_ABANDON_OPS || literals > OPTIMAL_ABANDON_LITERALS {
                    flag.store(true, core::sync::atomic::Ordering::Relaxed);
                    break;
                }
            }
            if let Some(end) = self.dead_end(i) {
                self.literals_through(i, end);
                i = end;
                continue;
            }
            i = self.optimal_block(i);
        }
        #[cfg(ndelta_research)]
        if crate::sync::env("NDTIME") {
            let t = stats::take();
            eprintln!(
                "dp {} cands {} blocks {} cand_ns {}",
                t[20], t[21], t[22], t[23]
            );
        }
    }
}
