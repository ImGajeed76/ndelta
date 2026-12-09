//! What a level does: [`Config`] and the settings [`crate::Options`] tune in it, the samples of
//! the data that pick a stream layout, and the limits on memory (suffix array, index tables).

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// How much more data than the input itself levels 4-6 build the suffix array over inside a
/// layer that expanded it ([`Config::with_expansion`]), bytes: the array takes about 10 bytes
/// of memory a byte at its peak (the array, the ranks and the prefix lengths at once), so an
/// expansion adds at most about 1 GiB to it (user's decision 8, 2026-11-10). On the L4/L5
/// tuning sample's pairs over 250 MB (46, levels 4-6) no delta changed but three PDF pairs that
/// needed over 1.5 GB (2.2-2.3 GB: 1.9-2.0 MB PDFs expanding to about 177 MB) and now take
/// 0.45-0.86 GB; plain inputs are not bounded (a coreutils tar, 66 MB, keeps its 2.0 GB and its
/// delta: a flat 96 MiB made it 4.7-11% larger, texinfo's 11-17%) (LOG hist round 36).
pub(crate) const SA_BUDGET: usize = 96 << 20;

/// A size limit in whole MiB as [`Config`] keeps it, `u16::MAX` for none (or 64 GiB and more).
#[allow(clippy::cast_possible_truncation)]
pub(super) const fn mib(bytes: usize) -> u16 {
    let m = bytes >> 20;
    if bytes == usize::MAX || m >= u16::MAX as usize { u16::MAX } else { m as u16 }
}

/// [`mib`]'s size back in bytes (`usize::MAX`: none).
const fn bytes(mib: u16) -> usize {
    if mib == u16::MAX { usize::MAX } else { (mib as usize) << 20 }
}

/// [`crate::sa::MAX_INPUT`] in MiB ([`Config::sa_max_mib`]).
#[allow(clippy::cast_possible_truncation)]
const SA_WHOLE_MIB: u16 = (crate::sa::MAX_INPUT >> 20) as u16;

/// The values of a [`Config`] that [`crate::Options::config`] sets from the options' limits, search
/// depth and cap on decoding time ([`Config::tunable`], [`Config::tuned`]).
#[derive(Clone, Copy)]
pub(crate) struct Tunable {
    pub(crate) slowdown_cap: u16,
    sa_max_mib: u16,
    limited: u64,
    pub(crate) depth: usize,
}

impl Tunable {
    /// `limits` applied ([`crate::Limits`]), within an expansion of `expanded_from` bytes: the
    /// suffix array's bound, the index tables' size, and the one-stream and random-data cut-offs.
    /// A limit left at its default leaves the level's value (and a research knob's) alone.
    #[allow(clippy::cast_possible_truncation)] // below 1 GiB: 1023 MiB at most; bits at most 30
    pub(crate) fn limit(&mut self, limits: &crate::Limits, expanded_from: usize) {
        use crate::limits::at;
        let field = |at: usize, k: u32, own: u64| if limits.changed(at) { u64::from(mib(limits.get(at))) } else { (own >> k) & 0xffff };
        let own = self.limited;
        let bits = if limits.changed(at::INDEX_BITS) { limits.get(at::INDEX_BITS) as u64 } else { own & 0xff };
        self.limited = bits | field(at::ONE_STREAM_MAX, 8, own) << 8 | field(at::SELF_STREAM_MAX, 24, own) << 24 | field(at::RANDOM_PARSE_MAX, 40, own) << 40;
        if limits.changed(at::SUFFIX_ARRAY_MAX) {
            // Within an expansion's bound as [`Config::with_expansion`] gives it.
            let mib = (limits.get(at::SUFFIX_ARRAY_MAX) >> 20) as u16;
            let bound = expanded_from.saturating_add(limits.get(at::SUFFIX_ARRAY_BUDGET)) >> 20;
            self.sa_max_mib = if expanded_from == 0 { mib } else { mib.min(u16::try_from(bound).unwrap_or(u16::MAX)) };
        }
    }
}

/// Encoder effort settings derived from a compression level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Config {
    pub(super) dense_stride: usize,
    pub(super) far_stride: usize,
    pub(super) margin: usize,
    pub(super) base_ways: usize,
    pub(super) target_ways: usize,
    pub(super) target_edge: usize,
    /// Like `target_edge`, for copies taken from the base, whose content the base index
    /// already finds.
    pub(super) base_copy_edge: usize,
    pub(super) suffix_array: bool,
    /// Whether text gets the suffix array (with `sa_side` and `sa_steps`) even without
    /// `suffix_array`: the hashed index missed most long repeats of large, heavily changed
    /// text (godot ru.po 0→4 at level 2: 1,548,472 → 1,411,338 bytes; fair3 tuning documents
    /// at level 2 3.15 → 2.90 MB, about brotli -D's size), for about twice the encode time
    /// of such text. Levels 2 and 3 (level 3 on fair12+13 tuning text: 212 of 1,608 pairs
    /// smaller, one larger, -2.0..-2.6% in total; encode +14..+25% in total, +1..+3% the median
    /// file).
    pub(super) text_suffix_array: bool,
    /// The most base and new data the suffix array is built over, MiB: [`crate::sa::MAX_INPUT`]'s,
    /// less inside a layer that expanded the input ([`Config::with_expansion`]). Research:
    /// `NDT_SAMAX` (bytes, rounded down to MiB).
    pub(super) sa_max_mib: u16,
    pub(super) sa_side: usize,
    pub(super) sa_steps: usize,
    pub(super) nice: usize,
    /// Copies are offered at every length up to this, and at their whole length: with only
    /// 24, long copies were split into 24-byte repeat copies (fair3 tuning L5 at 128: documents
    /// −1.16%, source −1.08%, for 2–5% more encode instructions).
    pub(super) all_lengths: usize,
    pub(super) skip_after: usize,
    /// The largest search step ([`skip_step`]): [`SKIP_MAX`], or `random_skip_max` in data
    /// that looks random ([`Shared::config_for`]).
    pub(super) skip_max: usize,
    pub(super) random_skip_max: u8,
    pub(super) greedy: bool,
    /// The greedy parse prices copies in level 0's raw operations' bytes ([`Pick::offer_raw`])
    /// instead of level 1's coded bits (level 0 on fair12-14 tuning text and 3,320 history
    /// pairs: median per file -0.05% data, -0.27% documents, -0.47% source, totals -0.4% to
    /// -1.0%; 2.8% fewer decode and 0.9% more encode instructions). Leaving the anchored
    /// alignment is priced as often as the parse's short detours came back ([`Parser::returns`]):
    /// with no price, larger deltas came out 1-2% smaller, but deltas under 100 bytes 25% larger
    /// at p99 (short far matches taken just before a long one could reach back over them).
    pub(super) raw_prices: bool,
    /// Whether operations are coded in the fast layout (static tables).
    pub(super) fast: bool,
    /// How a slower-decoding coding pays where this level weighs decoding time: it is kept
    /// where `size (1 + (s - 1) / slowdown_price)` beats the faster one's size, `s` its modelled
    /// slowdown ([`Work::cost`]), of the whole delta also where it is coded in segments
    /// ([`price_segments`]); 0: not weighed.
    pub(super) slowdown_price: usize,
    /// Percent of the fastest candidate's modelled decoding time a coding that
    /// `slowdown_price` weighs may take at most ([`Price::cap`]); 0: no cap.
    pub(super) slowdown_cap: u16,
    /// The limits a level's coding follows ([`crate::Limits`]), in one field (four took 2.7 KB
    /// of code more): bits 0-7 the index tables' largest size, log2 of positions
    /// ([`crate::Limits::index_bits`]); 8-23, 24-39 and 40-55 the one-stream, self-stream and
    /// random-parse bounds in MiB (`u16::MAX`: none; [`crate::Limits::one_stream_max`] and the
    /// others).
    pub(super) limited: u64,
    /// Modelled cycles (thousands) of the decoding around this delta that every coding of it
    /// shares (a layer's own work: the container layer's inflating and rebuilding,
    /// `Options::outer_work`), which the cap counts on both sides: it caps the whole decode.
    pub(super) outer_work: u32,
    /// Whether all of [`approximate`]'s choices are weighed by `slowdown_price` and
    /// `slowdown_cap`: difference literals too, and every variant is tried, not only where the
    /// first coding comes within a tenth of the best one. That pruning also kept slow codings
    /// out where nothing priced them (levels 4-6 without it: 17-19 of 5,650 tuning text deltas
    /// 3-41% smaller for 1.4x to 37x the decode instructions, LOG 2026-11-06).
    pub(super) approx_priced: bool,
    /// Whether text coded with the mixed literal models must also pay for decoding more slowly
    /// than without them, as `slowdown_price` weighs it ([`Shared::code_ops_mixed`]); the
    /// level's cap holds either way.
    pub(super) mixed_priced: bool,
    /// Whether the choices between a joined stream and the segments it replaces also weigh
    /// their modelled decoding times as `slowdown_price` does ([`Shared::join_weights`]): up to
    /// `SEGMENTS_PER_THREAD` segments a joined stream gives up no decoding thread, but text
    /// joined from windows decoded ~10% more slowly at the median on one core (up to 1.9x;
    /// LOG 2026-11-05).
    pub(super) price_joins: bool,
    /// Whether the parse prices with the adaptive model although the fast layout is tried
    /// (large changes, see [`Config::for_changed`]).
    pub(super) adaptive_prices: bool,
    /// Percent by which the fast layout may be larger than the adaptive one and still win;
    /// [`FAST_ALWAYS`]: kept without coding the adaptive one.
    pub(super) fast_slack: u16,
    /// Whether this is a lower level's body for a higher level, which keeps the smallest
    /// (`Options::fallback`): the fast/adaptive layout choice by size alone.
    pub(super) fallback: bool,
    /// Whether the greedy parser looks one position ahead before taking a match.
    pub(super) lazy: bool,
    /// Percent by which a separated-literal delta may be larger and still be preferred.
    pub(super) separate_slack: u16,
    /// Whether the base away from the edits is indexed too.
    pub(super) far: bool,
    /// Whether long strings of the base are indexed too.
    pub(super) long: bool,
    /// Whether long strings of the new data are indexed too, for target copies.
    pub(super) long_target: bool,
    /// Whether the parser tries the older repeated target distances.
    pub(super) older_targets: bool,
    /// The base index has `1 << index_shrink` times fewer buckets than indexed positions
    /// would suggest: smaller tables stay in cache while filling.
    pub(super) index_shrink: u8,
    /// Whether binary data is parsed by [`Parser::scan`] and coded by [`scan_coding`].
    pub(super) scan: bool,
    /// Whether approximate copies of machine code are tried in every variant, rather than
    /// the two that estimates pick.
    pub(super) approx_search: bool,
    /// Whether the shared base index is sparse (`far_stride`) everywhere and each parser
    /// indexes the base densely only around where its parse leaves a diagonal.
    pub(super) touch: bool,
    /// Whether segments of binary data may code their literals with the second, slower to
    /// decode model ([`crate::model::LitCoder::mix_binary`]), where that is smaller.
    pub(super) mixed_literals: bool,
    /// Whether approximate copies' change flags also know whether the maps of reference
    /// targets predict a change there (smaller, slower to decode).
    pub(super) predicted_flags: bool,
    /// Whether large binary data is coded in segments of the level's smallest size
    /// (`min_binary_segment_log`) on any thread count rather than about two per thread: the
    /// optimal parse spends most of its time where the data changed most, and with large
    /// segments the threads waited for the slowest; each segment also picks its own coding of
    /// approximate copies (fresh3 binaries at level 3, 2 threads: -4.3% size, 1.16x faster).
    pub(super) small_binary_segments: bool,
    /// Text segments cover at least `1 << text_segment_log` bytes: smaller ones decode (and
    /// encode) on more threads, larger ones are smaller. Level 3 at 20 rather than 21: data
    /// tuning (48 pairs) decode 1.18× faster, encode 2.3×, 2.5% larger; level 5 keeps 21.
    pub(super) text_segment_log: u32,
    /// Text is parsed and coded as one stream on one thread, not in windows on all threads:
    /// windows parsed apart cannot copy from each other, which new text needs (a 6 MB CSV of
    /// recomputed numbers: 289,618 bytes in windows, 254,306 as one stream; brotli -D 261,424).
    pub(super) text_one_stream: bool,
    /// Binary data whose segments would decode on one thread anyway (at most
    /// `SEGMENTS_PER_THREAD` of them) is also coded as one stream, kept where smaller (see
    /// [`Shared::one_stream`]).
    pub(super) binary_one_stream: bool,
    /// Binary data up to `SELF_STREAM_MAX` (at levels 2-3 at most `SEGMENTS_PER_THREAD` segments,
    /// decoded on one thread anyway) that repeats itself across its segments is also coded as
    /// one stream, kept where smaller: the fast levels' share of [`Shared::one_stream`]'s rule
    /// (see `BINARY_SELF_STREAM`).
    pub(super) binary_self_stream: bool,
    /// Text literals of every segment are coded with the mixed model's seeded order-2
    /// contexts ([`crate::model::LitCoder::seed_from`]), wherever smaller.
    pub(super) text_order2: bool,
    /// Whether level 6's literals may be coded by context mixing (the `cm` feature,
    /// `Options::cm`).
    pub(super) cm: bool,
    /// Whether inline codings weigh the lowest raw bits of fresh distances by their
    /// candidates' content ([`crate::soft`]).
    pub(super) soft_sources: bool,
    /// Whether the new data is text whatever its bytes look like: the word layer's rewritten
    /// text, whose code bytes are not printable.
    pub(super) text: bool,
    /// The `nice` length for text that is mostly digits and structure (JSON, CSV, YAML; at
    /// least `STRUCTURED_SHARE`%), whose long repeats the optimal parse codes better than
    /// taking them whole (fair3 tuning data L5 at 512: −0.37% for 9% more instructions, 8 MB
    /// of new JSON −2.0%; documents, whose share is lower, took twice as long for nothing).
    /// 0: never.
    pub(super) structured_nice: usize,
    /// Text windows (parsed on all threads) see the new data before them: copies from it, and
    /// only the joined stream is coded (a 6 MB CSV of recomputed numbers at level 3: 392,433
    /// bytes in windows parsed apart, 284,243 as one stream).
    pub(super) text_window_prefix: bool,
    /// Also binary data in at most `SEGMENTS_PER_THREAD` segments, heavily changed, where
    /// smaller than its segments (see `binary_segments` in lib.rs). Level 3 only: it parses
    /// such data twice, and at level 2 that cost 14-37% more encode time on large binaries
    /// for at most 0.2% (tuning sets, 2026-11-02 LOG).
    pub(super) binary_window_prefix: bool,
    /// [`Parser::scan`] extends a base copy along its diagonal as an approximate copy while
    /// at least this many bytes of each `FOLLOW_BLOCK` match there (0: never).
    pub(super) follow: usize,
    /// Whether the scan parse's binary segments are also coded in the separated layout,
    /// which is kept where the fast layout is `RACE_MARGIN`% larger. Off at level 1 since
    /// b4b4135: binary tuning half (53 pairs) 7% larger, 1.4× faster to decode, 1:many at
    /// 1 Gbit/s 1.25 → 1.01 against zstd, 1:1 at 100 Mbit/s 0.49 → 0.42, at 10 Mbit/s 0.51 →
    /// 0.53 (that cell is level 1's too).
    pub(super) race: bool,
    /// The optimal parse of heavily changed binary data takes a stretch along the diagonal
    /// that matches in most places, at least this long, as one approximate copy instead of
    /// parsing it (0: never).
    pub(super) approximate_runs: usize,
    /// In x86-64 code, the shortest run along a diagonal whose differing bytes all lie in
    /// reference fields that the optimal parse takes as one approximate copy (0: never).
    pub(super) field_runs: usize,
    /// Set on a parse that took approximate copies: it can only be coded as such.
    pub(super) approx_parse: bool,
    /// Set on a scan parse that followed a diagonal approximately (`follow`): only the fast
    /// layout's approximate variant ([`scan_coding`]) codes its copies.
    pub(super) approx_copies: bool,
    /// Copy candidates of this length end the optimal parser's block a few nodes later,
    /// with the one of them that reaches furthest for its source (0: never; see
    /// `GOOD_MAX_LEN`).
    pub(super) good: usize,
    /// Price added to every copy the optimal parse offers, in `1 / 2^PRICE_FRAC` bits.
    /// Level 2 at 2 bits for text: the second form's fitted tables made copies dearer than
    /// the parse priced them (fair3 tuning at level 2: documents -0.31%, data -0.18%, source
    /// +0.20%; 4 bits: -0.30%, +0.07%, +0.82%). Binary data has none (`Shared::config_for`).
    pub(super) copy_price: u32,
    /// A repeat or diagonal candidate this long ends the search for a position (see
    /// `REP_ENOUGH`). Level 2 at 32: fair3 tuning documents -0.11%, data -0.32% (an
    /// Oxford covid policy CSV 1->2, rows of commas: 22,433 -> 15,943 bytes), source +0.00%;
    /// bigcorpus binaries -0.45%, fonts -0.23%.
    pub(super) rep_enough: usize,
    /// `rep_enough` for text (0: the same): inside a copy that goes on for a few more bytes,
    /// a new one rarely starts that the parse would rather take (see `TEXT_REP_ENOUGH`).
    pub(super) text_rep_enough: usize,
    /// Whether target candidates the target index finds in text are extended back over the
    /// bytes before them that match too, as base candidates are: the index holds the starts
    /// of copied stretches only near their edges, and the parse does not look at every
    /// position (`rep_enough`), so it often finds a repeat of new text a few bytes in (level 3,
    /// fair12-14 tuning text: -0.70% in total, 300 of 2,330 pairs 1% smaller and 28 larger,
    /// for 4% more encode instructions). Not the long index's or the suffix array's candidates:
    /// with the long index's -0.75% but more pairs larger (p90 +0.16%, not +0.01%), with the
    /// suffix array's -0.58% (p90 +0.20%).
    pub(super) target_back: bool,
    /// New text may refer to the static dictionary's words ([`crate::dict`]).
    pub(super) words: bool,
    /// Offers words after underscores and at ASCII case transitions.
    pub(super) word_parts: bool,
    /// Whether small codings of text parsed for the adaptive coder are also tried in the fast
    /// layout, kept where smaller (level 4: [`FAST_TRIAL_MAX`]).
    pub(super) fast_trial: bool,
    /// The modelled one-thread work of parsing text (nanoseconds per 1000 bytes of new data):
    /// fixed, and per mille of samples unmatched (see [`Shared::work_threads`]); `(0, 0)`: not
    /// modelled, as many threads as asked.
    pub(super) parse_work: (u64, u64),
    /// Whether text gets the parsers' own dense indexes around where they leave diagonals
    /// (`touch`), a shared index of every `TEXT_FAR_STRIDE`th position, and target copies
    /// indexed only at their edges (`TEXT_TARGET_EDGE`). The parsers' indexes add ways near
    /// the edits: smaller and faster (level 3, see `TEXT_FAR_STRIDE`).
    pub(super) text_touch: bool,
}

pub(crate) const MAX_LEVEL: u8 = 6;

/// After `skip_after` positions without a match, the search step grows by one every
/// `1 << SKIP_SHIFT` further misses, so incompressible stretches are crossed quickly.
const SKIP_SHIFT: u32 = 5;

/// The search step after `beyond` misses past `skip_after`, at most `SKIP_MAX`. Unbounded,
/// it crossed hundreds of kilobytes of compressed data in kilobyte steps and missed the
/// matches between its frames (Arch packages at level 2: sdl2 1,015,404 → 1,008,465 bytes,
/// hdiffz 1,008,701; packages2 L1/L2 −2.6%/−0.16%, executables L1 −0.6…−0.9%, L2 −0.12…−0.15%,
/// fonts L1 −2.0%, text identical).
pub(super) fn skip_step(beyond: usize, max: usize) -> usize {
    (1 + (beyond >> SKIP_SHIFT)).min(max)
}

/// See [`skip_step`]. Odd, so that the searched positions move through every alignment: 16
/// sampled one phase of aligned machine code and missed a moved copy for 40 KB (the arm64
/// insertion test at level 1: 40,819 bytes, 7,636 with 15).
const SKIP_MAX: u8 = 15;

/// Levels 0 and 1 cross random-looking data (compressed packages) in steps of up to this:
/// the lookups every 15 bytes, each a cache miss in a large index, were most of their encode
/// time (thunderbird's 86 MB package at level 0: 1.13 s CPU, 0.21 s with unbounded steps).
/// Sweep over 237 package pairs: 31, 63, 255 made the deltas 0.10/0.23/0.62% larger for
/// 0.56/0.37/0.24x the CPU at level 0 (level 1 0.08/0.19/0.49%, 0.70/0.50/0.38x); executables
/// and fonts gained little time from any cap. Odd, as [`SKIP_MAX`].
const RANDOM_SKIP_MAX: u8 = 63;

/// [`RANDOM_SKIP_MAX`] applies to new data of at least this size (all of it, not the segment:
/// level 1 parses a 2 MiB package in 128 KiB segments): in small PNGs and
/// office files (medians 70 and 150 KiB) it cost 0.2-0.4% at levels 0/1 for 1.03-1.05x the
/// speed, while packages under 1 MiB gained 0.11 s over 69 pairs.
pub(super) const RANDOM_SKIP_MIN: usize = 1 << 20;

/// Positions outside the changed region the target index is sized for: the parser indexes
/// those only at the edges of copies. Clearing a table sized for all of the new data took
/// longer than the rest of a single edit's encode.
pub(super) const TARGET_SPAN_SLACK: usize = 1 << 18;

/// The levels that index the new data only at the edges of copies size the target index for
/// this fraction of it: a quarter made a table larger than the cache for no gain (L1 sizes
/// within +-0.05%, tarballs 1.07x faster with a sixteenth). Small data keeps a quarter, up
/// to `TARGET_SPAN_SMALL` positions.
pub(super) const TARGET_SPAN_DIV: usize = 16;
pub(super) const TARGET_SPAN_SMALL: usize = 1 << 16;

/// From this many changed bytes on, the optimal parser prices adaptively even at the levels
/// that use the static tables for small edits. Until 2026-11 such deltas were also only coded
/// adaptively (the rule predates the fast layout's second form); level 3 now keeps the fast
/// layout there too where its slack allows: fair12-14 tuning pairs (3->4, 0->4), 168 of 2,330
/// changed, those +1.6% median (within the slack; 22 smaller), decoded in 0.21x the
/// instructions (median); all pairs +0.51% in total, decode instructions -19%, encode +2.9%.
const ADAPTIVE_MIN_CHANGED: usize = 64 << 10;

/// Positions [`Shared::unmatched_reaches`] samples, and the bytes it looks up at each.
pub(super) const UNMATCHED_SAMPLES: usize = 1024;
pub(super) const UNMATCHED_LEN: usize = 8;
/// Positions [`Shared::missing_share`] looks a sample up from, and, where at least
/// `REPEAT_MIN` per mille of samples are unmatched, the bytes after a sample that must occur
/// earlier in the new data for it to count as found, read at every `REPEAT_STRIDE`th
/// position ([`repeats_before`]). Fitted with [`Config::parse_work`] (see [`OPTIMAL_WORK`]):
/// from 16, 32, 64, 128, 256, 512, 1,024 and 2,048 positions and repeats of 0, 16, 32, 64,
/// 128 and 256 bytes, 256 and 64 were within 0.02 of the best mean |log| error at every
/// level (levels 0-3, look 256 without repeats: 0.33, 0.38, 0.42, 0.43; with 64-byte
/// repeats 0.29, 0.35, 0.39, 0.40), and asked of `EXTEND_SAMPLES` of the samples not found
/// from their own positions, 0.31, 0.36, 0.39, 0.41 (32: 0.35, 0.36, 0.39, 0.41) for a
/// fraction of the lookups. Below `REPEAT_MIN` the share hardly moves the modelled work, and
/// the scan over the new data would cost light edits at level 0 up to a sixth of their
/// encode.
pub(super) const SHARE_LOOK: usize = 256;
pub(super) const EXTEND_SAMPLES: usize = 64;
pub(super) const REPEAT_LEN: usize = 64;
const REPEAT_STRIDE: usize = 48;
pub(super) const REPEAT_MIN: usize = 10;
/// Bytes a key of [`repeats_before`] hashes, and the table entries it may visit a position
/// read on average.
const REPEAT_KEY: usize = 16;
const REPEAT_VISITS: usize = 4;
/// Compares of a sample's bytes at one distance that may fail before [`repeats_before`] stops
/// asking there.
const REPEAT_TRIES: u8 = 4;

/// Binary segments where at least this percentage of samples is unmatched count as heavily
/// changed: there the parse prices literals with the mixed model, and copy flags are in the
/// contexts of binary bytes. Elsewhere either reshaped the parse at a loss (fewer copies to
/// chain into approximate ones).
pub(super) const HEAVY_CHANGE_UNMATCHED: usize = 40;

/// Segments of binary data coded in fewer than this many bytes on average are joined into
/// groups coded in about `JOIN_SEGMENTS_TARGET` bytes each: each segment pays for its own
/// models and tables. Sparse changes (one byte in every 4 KB of 50 MB at level 3, 8 threads):
/// 22,165 -> 14,212 bytes, decoding on fewer threads (38 -> 68 ms); l1/bin -0.18%, the
/// other binary tuning sets unchanged.
pub(super) const JOIN_SEGMENTS_BELOW: usize = 1024;
pub(super) const JOIN_SEGMENTS_TARGET: usize = 4096;

/// Large binary deltas also code groups of segments, about `JOIN_GROUPS` of them, as one
/// stream each, kept where smaller: each segment's models start afresh, which costs most in
/// large binaries changed throughout.
pub(super) const JOIN_GROUPS: usize = 16;
/// Bytes a joined group's entry is assumed to take beyond a segment's.
pub(super) const JOINED_ENTRY: usize = 4;

/// The log2 size of the blocks [`Parser::dead_end`] judges (research
/// `NDT_STRETCHLOG`).
pub(super) const STRETCH_LOG: usize = 12;

/// The order-0 entropy (bits in all) from which an `n`-byte block counts as random: 8 bits a byte
/// less twice the bias of the estimate on uniformly random bytes, `(256 - 1) / (2 n ln 2)` a byte
/// (0.045 bits at 4 KiB, 0.18 at 1 KiB; the estimate's spread is a tenth of that).
pub(super) fn random_block_bits(n: usize) -> f64 {
    let n = f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    8.0 * n - 255.0 / core::f64::consts::LN_2
}

/// Binary segments that look random and where at least this percentage of samples is
/// unmatched get the fastest level's scan: no tuning-set segment comes close. Research
/// (`NDT_UNMATCHEDGREEDY`, hist round 45): another percentage.
pub(super) const UNMATCHED_GREEDY: usize = 99;

/// [`Config::binary_one_stream`] from level 4 on (`NDT_BINJOIN=0` off, `=1` on at every
/// level). Fonts and images of 2-32 MiB
/// from the earlier sets (170 pairs): level 4 0.6% smaller, encode 8% longer, decode 5% faster;
/// level 5 0.6%, encode 5%; level 3 3.4% smaller but encode 2.5x and decode 23% longer, level 2
/// 1.9%, 2.6x, 27% (LOG 2026-10-30).
const BINARY_ONE_STREAM: bool = true;

/// [`Config::binary_self_stream`] at level 3 (`NDT_SELFSTREAM=0` off, `=1` on at every level).
/// Overfit audit (2026-10-31, tuning sets of every category): at level 3 it codes
/// PNG screenshots' repeating pixel rows as one stream: 93 of 380 image pairs (29 files)
/// smaller, median -2.4% of those, images -0.42% in total without the animated PNG it was
/// made for, decode 0.94x, encode +12% on images (+1.3% at the median); text, packages and
/// executables unchanged. At levels 1 and 2 it changed only that animated PNG (and three fonts
/// at level 1) for 3-6% more encode time on all fonts and packages at level 1: off there.
const BINARY_SELF_STREAM: bool = true;
/// [`Config::binary_self_stream`] applies up to this size of new data: eight of level 2's
/// segments (level 1's are a quarter of that, decoded on up to four threads; one stream there
/// decoded the changed pairs of 2-8 MiB 9% slower).
pub(crate) const SELF_STREAM_MAX: usize = 8 << 20;

/// See [`Shared::one_stream`].
pub(super) const ONE_STREAM_UNMATCHED: usize = 75;
pub(super) const ONE_STREAM_SELF: usize = 10;

/// Whether `found` fails for at least `percent` percent of `UNMATCHED_SAMPLES` positions
/// spread below `last` (none: only for 0), where it holds for those `kept` holds for without
/// being asked. Decided as soon as the positions left cannot change the answer: where most are
/// missed, after the first `percent` percent of them (a lookup that misses tries every way of
/// every position it may be found from), and the kept ones count from the start.
pub(super) fn misses_reach(
    last: usize,
    (share, of): (usize, usize),
    kept: impl Fn(usize) -> bool,
    mut found: impl FnMut(usize) -> bool,
) -> bool {
    let samples = (0..last).step_by((last / UNMATCHED_SAMPLES).max(1));
    // `missed * of / tried >= share`, in whole numbers.
    let need = share * samples.len();
    let asked = samples.filter(|&i| !kept(i));
    let (mut left, mut missed) = (asked.clone().count(), 0);
    for i in asked {
        if missed * of >= need || (missed + left) * of < need {
            break;
        }
        left -= 1;
        missed += usize::from(!found(i));
    }
    missed * of >= need && (last > 0 || share == 0)
}

/// How many of `samples` (ascending positions of `new`, each followed by at least `len` bytes,
/// `len` at least `REPEAT_STRIDE + REPEAT_KEY - 1`) have their next `len` bytes also at an
/// earlier start in `new`. The samples' keys (hashes of `REPEAT_KEY` bytes) at each of their
/// first `REPEAT_STRIDE` positions go into a table, and `new` is read at every
/// `REPEAT_STRIDE`th position up to the last sample: an earlier occurrence starting anywhere
/// has one of its first `REPEAT_STRIDE` positions there, holding the key of the sample's at
/// the same distance. Gives up (the samples not found so far count as not repeated) after
/// `REPEAT_VISITS` table entries a position read, so that keys many samples share cannot make
/// it slow, and asks a sample at one distance no more after `REPEAT_TRIES` failed compares.
/// (Slots are below the table size.)
#[allow(clippy::cast_possible_truncation)]
pub(super) fn repeats_before(new: &[u8], samples: &[usize], len: usize) -> usize {
    let Some(&last) = samples.last() else {
        return 0;
    };
    let key = |p: usize| {
        let (words, _) = new[p..p + REPEAT_KEY].as_chunks::<8>();
        words
            .iter()
            .fold(0u64, |h, w| (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    };
    let bits = (samples.len() * REPEAT_STRIDE * 4).next_power_of_two().ilog2();
    let mask = (1usize << bits) - 1;
    // Per slot: the key's high 32 bits, and the sample number times `REPEAT_STRIDE` plus the
    // distance, plus one (0: empty); linear probing.
    #[allow(clippy::disallowed_methods)] // a slot or a flag a sample (at most `UNMATCHED_SAMPLES`)
    let mut table = vec![(0u32, 0u32); 1 << bits];
    for (n, &i) in samples.iter().enumerate() {
        // A key once a sample: in a run of one repeated pattern all distances have the same.
        let mut keys = [0u64; REPEAT_STRIDE];
        for j in 0..REPEAT_STRIDE {
            let k = key(i + j);
            keys[j] = k;
            if keys[..j].contains(&k) {
                continue;
            }
            let mut at = (k >> (64 - bits)) as usize;
            while table[at].1 != 0 {
                at = (at + 1) & mask;
            }
            table[at] = ((k >> 32) as u32, (n * REPEAT_STRIDE + j + 1) as u32);
        }
    }
    #[allow(clippy::disallowed_methods)] // a slot or a flag a sample (at most `UNMATCHED_SAMPLES`)
    let mut found = vec![false; samples.len()];
    // Compares that failed per slot: a key common in the data (indentation, a table rule)
    // would otherwise be compared at each of its occurrences (8 MB of Markdown: 73 M
    // instructions, the encode's own 65 M).
    #[allow(clippy::disallowed_methods)] // a slot or a flag a sample (at most `UNMATCHED_SAMPLES`)
    let mut failed = vec![0u8; 1 << bits];
    let mut count = 0;
    let mut budget = (last / REPEAT_STRIDE + 1) * REPEAT_VISITS;
    let mut at_new = 0;
    while at_new < last + REPEAT_STRIDE && count < samples.len() {
        let k = key(at_new);
        let mut at = (k >> (64 - bits)) as usize;
        while let (tag, id @ 1..) = table[at] {
            budget = match budget.checked_sub(1) {
                Some(left) => left,
                None => return count,
            };
            let (n, j) = ((id as usize - 1) / REPEAT_STRIDE, (id as usize - 1) % REPEAT_STRIDE);
            let i = samples[n];
            if tag == (k >> 32) as u32 && !found[n] && failed[at] < REPEAT_TRIES && at_new >= j && at_new - j < i {
                if new[at_new - j..at_new - j + len] == new[i..i + len] {
                    found[n] = true;
                    count += 1;
                } else {
                    failed[at] += 1;
                }
            }
            at = (at + 1) & mask;
        }
        at_new += REPEAT_STRIDE;
    }
    count
}

/// Percentage of `UNMATCHED_SAMPLES` positions of `new` whose next 16 bytes occur earlier in
/// `new`, before the window of `segment` bytes they are in: what windows parsed apart cannot
/// copy. Positions at multiples of 8 are kept in a table, first occurrences only, so a
/// sample's 16 bytes are found through the 8-byte key at one of its first 8 positions.
/// (Slots are below the table size; positions fit 32 bits: longer data, past any default
/// [`crate::Limits::one_stream_max`], is not measured.)
#[allow(clippy::cast_possible_truncation)]
pub(super) fn self_share(new: &[u8], segment: usize) -> usize {
    let last = new.len().saturating_sub(16);
    if last == 0 || segment == 0 || new.len() >= u32::MAX as usize {
        return 0;
    }
    let key = |p: usize| new[p..].first_chunk::<8>().map_or(0, |k| u64::from_le_bytes(*k));
    let bits = (new.len() / 8 * 2).max(2).next_power_of_two().ilog2();
    let slot = |k: u64| (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - bits)) as usize;
    let mask = (1usize << bits) - 1;
    // Positions plus one (0: empty), with linear probing.
    #[allow(clippy::disallowed_methods)] // encoder: 4 bytes a slot, one for 4 bytes of data at most (rounded up), of data coded as one stream (`crate::stream_held`)
    let mut table = vec![0u32; 1 << bits];
    let mut p = 0;
    while p + 8 <= new.len() {
        let k = key(p);
        let mut at = slot(k);
        loop {
            match table[at] {
                0 => {
                    table[at] = (p + 1) as u32;
                    break;
                }
                q if key(q as usize - 1) == k => break,
                _ => at = (at + 1) & mask,
            }
        }
        p += 8;
    }
    let first = |k: u64| {
        let mut at = slot(k);
        loop {
            match table[at] {
                0 => return None,
                q if key(q as usize - 1) == k => return Some(q as usize - 1),
                _ => at = (at + 1) & mask,
            }
        }
    };
    let step = (last / UNMATCHED_SAMPLES).max(1);
    let (mut tried, mut found) = (0, 0);
    for i in (0..last).step_by(step) {
        let start = i / segment * segment;
        tried += 1;
        let hit = (0..8).any(|j| {
            first(key(i + j))
                .is_some_and(|q| q >= j && q - j < start && new[q - j..q - j + 16] == new[i..i + 16])
        });
        found += usize::from(hit);
    }
    found * 100 / tried
}

/// Percentage of sampled places of new text that the base must miss for level 2 to
/// build the suffix array (see `Config::text_suffix_array`, `Shared::missing_reaches`). Over
/// 4,400 level-2 text pairs of the matrix, the array saved by missing share: 0–19% 0.05–0.15%,
/// 20–29% 0.35%, 30–39% 1.2%, 40–49% 5.4% (godot uk.po 0→4, 49%: 1,627,204 → 1,474,366).
pub(super) const TEXT_SA_UNMATCHED: usize = 30;
/// Per mille of sampled places of the new data that the base must miss for levels 4-6 to build
/// the suffix array ([`Shared::with_missing_sa`]; `NDT_SAMISS` with `ndelta_knobs`, 0: always). The
/// array costs time by the bytes between the common prefix and suffix, however little changed
/// there, and finds more only where the hashed index leaves much unmatched: on 144 text pairs at
/// level 4, where the parse visited under 0.5% of the new bytes the array saved nothing for 20
/// times level 3's whole encode; above 6%, 2% for 0.45 of one. At 100 (core round 34, 860 text
/// tuning pairs) level 4 of text encodes in 0.79 of the time for +0.01% total size, and fonts,
/// images, pdf, office, executables and packages keep their bytes up to 200.
pub(super) const SA_MISSING_PER_MILLE: usize = 100;
/// The match a sample of [`SA_MISSING_PER_MILLE`] needs to count as found (`NDT_SAMISSLEN`): in
/// repetitive binary data eight bytes ([`UNMATCHED_LEN`]) match somewhere by chance, where the
/// array still finds the longer copy (at 8 bytes, images and text tables lost 1% at level 4).
pub(super) const SA_MISSING_LEN: usize = 32;
/// The shortest match the suffix array adds for text: shorter ones it finds far away cost
/// more than they save (owid co2 csv 0->4 at level 2: 3,323,271 bytes without the suffix
/// array, 3,403,418 with all its matches from 3 bytes, 3,328,409 from 12; ru.po 0->4
/// 1,548,467, 1,415,721 and 1,411,338). 12 until the structured-text rule below kept the array
/// from such tables: from 6, fair12-14 tuning pairs (3->4, 0->4) at level 3 changed in 573 of
/// 2,330, those median -0.73% (15 larger, at most +2.6%), encode +2.6%; all -0.72% in total
/// (documents -1.2%), encode +2.0%; level 2 -0.49%, encode +1.7%.
pub(super) const TEXT_SA_MIN: usize = 6;
/// Text with at least this share of digits and structure (`structured_share`) gets no
/// suffix array: in CSV tables of numbers it cost encode time and size (owid co2 0->4 at
/// level 2 +0.2% in 1.7x the time, the Pokemon encounters +0.7%), where JSON (jsdelivr
/// package-lock -2.5%, 31% structure) and C++ (15%) gained. The owid table is 83%,
/// the encounters 96%.
pub(super) const TEXT_SA_STRUCTURED: usize = 50;
/// Binary data larger than this keeps its windows on all threads (one thread parses about
/// 1 MB/s at that level).
pub(crate) const ONE_STREAM_MAX: usize = 32 << 20;

/// Whether the byte frequencies over a sample of `data` are nearly uniform: at least
/// `RANDOM_BITS` bits of order-0 entropy per byte (random 1 MiB: 7.99).
#[allow(clippy::cast_precision_loss)]
pub(crate) fn looks_random(data: &[u8]) -> bool {
    let mut counts = [0u32; 256];
    let step = (data.len() / TEXT_SAMPLE_CHUNK / RANDOM_SAMPLE_CHUNKS).max(1);
    let mut n = 0u32;
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        for &b in chunk {
            counts[usize::from(b)] += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            n += chunk.len() as u32;
        }
    }
    if n == 0 {
        return false;
    }
    let total = f64::from(n);
    let bits: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = f64::from(c) / total;
            -p * crate::math::log2(p)
        })
        .sum();
    bits >= RANDOM_BITS
}

const RANDOM_SAMPLE_CHUNKS: usize = 64;
const RANDOM_BITS: f64 = 7.9;

/// A repeat, diagonal or proportional candidate this long skips the index search.
pub(super) const REP_ENOUGH: usize = 16;

/// `rep_enough` for text at levels 2 and 3: a repeat that goes on for as long as the shortest
/// base copy. Most of the optimal parse's nodes lie inside copies it already holds; searching
/// the indexes there rarely found a copy it would rather start (fair12-14 tuning text, 2,330
/// pairs, level 3, one thread, with `target_back`; size total / encode instructions total /
/// median per pair: 16 -0.70% / 1.04 / 1.03, 8 -0.62% / 0.93 / 0.98, 6 -0.57% / 0.88 / 0.95, 4
/// -0.47% / 0.83 / 0.93, 3 -0.28% / 0.80 / 0.92). Level 2 had 32: with 4 -0.51%, 0.76 / 0.90.
const TEXT_REP_ENOUGH: usize = MIN_BASE_COPY;

/// Base copies at least this long anchor the greedy parser: the position aligned with them
/// stays a candidate after it wanders off to short matches elsewhere.
pub(super) const ANCHOR_LEN: usize = 32;

/// Base sources this close to the anchored position do not count as leaving it.
pub(super) const ANCHOR_NEAR: usize = 64;

/// Estimated bits by which the next position's match must beat the current one for the lazy
/// parser to emit a literal first.
pub(super) const LAZY_MARGIN: i64 = 12;

/// The shortest copy from the last target distance the greedy prices as a repeat
/// ([`Pick::target_at`]).
pub(super) const REPEAT_TARGET_MIN: usize = 4;

impl Config {
    /// The settings for `changed` bytes of new data between the common prefix and suffix:
    /// the static tables price small edits well and quickly, large ones badly, so those are
    /// priced with the adaptive model (the fast layout is still tried).
    pub(crate) fn for_changed(self, changed: usize) -> Self {
        Self {
            adaptive_prices: self.fast
                && !self.greedy
                && changed >= crate::tune::get("ADAPTMIN", ADAPTIVE_MIN_CHANGED),
            ..self
        }
    }

    /// Whether the parse prices with the fast layout's static tables.
    pub(super) const fn fast_prices(self) -> bool {
        self.fast && !self.adaptive_prices
    }

    /// The settings with text literals coded in seeded order-2 contexts wherever smaller
    /// (level 6, on its own parse and on those of the levels below that it tries: the fair3
    /// tuning L4 parse of a few new sentences was smaller than L5's).
    pub(crate) const fn without_mixed_literals(self) -> Self {
        Self { mixed_literals: false, ..self }
    }

    /// The same with small text codings also tried in the fast layout ([`Config::fast_trial`]).
    pub(crate) const fn with_fast_trial(self) -> Self {
        Self { fast_trial: true, ..self }
    }

    /// [`Config::limited`] of index bits and the three bounds in MiB.
    pub(super) const fn limited_of(bits: u32, [one, own, random]: [u16; 3]) -> u64 {
        bits as u64 | (one as u64) << 8 | (own as u64) << 24 | (random as u64) << 40
    }

    /// The index tables' largest size, log2 ([`crate::Limits::index_bits`]).
    #[allow(clippy::cast_possible_truncation)] // a field of 8 bits
    pub(crate) const fn index_bits(self) -> u32 {
        (self.limited & 0xff) as u32
    }

    /// The one-stream, self-stream and random-parse bounds in bytes (`usize::MAX`: none).
    #[allow(clippy::cast_possible_truncation)] // fields of 16 bits
    pub(crate) const fn stream_maxima(self) -> (usize, usize, usize) {
        (bytes((self.limited >> 8) as u16), bytes((self.limited >> 24) as u16), bytes((self.limited >> 40) as u16))
    }

    /// The cap on decoding time (tests).
    #[cfg(test)]
    pub(crate) const fn slowdown_cap(self) -> u16 {
        self.slowdown_cap
    }

    /// The values [`crate::Options::config`] tunes ([`Tunable`]).
    pub(crate) const fn tunable(&self) -> Tunable {
        Tunable { slowdown_cap: self.slowdown_cap, sa_max_mib: self.sa_max_mib, limited: self.limited, depth: 1 }
    }

    /// The same with `t` (from [`Config::tunable`]): its cap, suffix array bound and limits, and
    /// searching `t.depth` times as far ([`crate::Options::search_depth`]): ways in the hashed
    /// indexes, the suffix array's candidates on each side and steps, the match length that ends
    /// a search, and the misses before the parser skips ahead.
    pub(crate) const fn with_tunable(self, t: Tunable) -> Self {
        Self {
            slowdown_cap: t.slowdown_cap,
            sa_max_mib: t.sa_max_mib,
            limited: t.limited,
            base_ways: self.base_ways.saturating_mul(t.depth),
            target_ways: self.target_ways.saturating_mul(t.depth),
            sa_side: self.sa_side.saturating_mul(t.depth),
            sa_steps: self.sa_steps.saturating_mul(t.depth),
            nice: self.nice.saturating_mul(t.depth),
            skip_after: self.skip_after.saturating_mul(t.depth),
            ..self
        }
    }

    /// The same with words offered at identifier parts.
    pub(crate) fn with_word_parts(self, word_parts: bool) -> Self {
        Self { word_parts: crate::tune::get("WORD_PARTS", usize::from(word_parts)) == 1, ..self }
    }

    /// The same for a lower level's body coded for a higher level ([`Config::fallback`]).
    pub(crate) const fn fallback(self) -> Self {
        Self { fallback: true, ..self }
    }

    /// Level 4's settings from level 5's (`Options::level`): without mixed literals, small text
    /// codings also tried in the fast layout, decoding time capped at [`LEVEL4_SLOWDOWN_CAP`].
    pub(crate) fn single(self) -> Self {
        let cap = u16::try_from(crate::tune::get("SLOWCAP", LEVEL4_SLOWDOWN_CAP.into())).unwrap_or(u16::MAX);
        Self { slowdown_cap: cap, ..self.without_mixed_literals().with_fast_trial() }
    }

    /// The same for data a layer expanded from `input` bytes of the caller's input (0: the input
    /// itself, [`Options::expanded_from`](crate::Options)): levels 4-6 build the suffix array
    /// over at most the input and `budget` more ([`crate::Limits::suffix_array_budget`], down to a MiB). Its memory follows the input's size, as
    /// the hashed indexes' does, and not what a container holds inside it: a 1.9 MB PDF's
    /// images expand to 177 MB, whose array took 2.2 GB. Research: `NDT_SABUDGET` (bytes).
    pub(crate) fn with_expansion(self, input: usize, budget: usize) -> Self {
        if input == 0 || !self.suffix_array {
            return self;
        }
        let max = input.saturating_add(crate::tune::get("SABUDGET", budget)) >> 20;
        Self { sa_max_mib: self.sa_max_mib.min(u16::try_from(max).unwrap_or(u16::MAX)), ..self }
    }

    /// [`Config::sa_max_mib`] in bytes.
    pub(crate) const fn sa_max(self) -> usize {
        (self.sa_max_mib as usize) << 20
    }

    /// The same inside a layer whose own decoding takes `cycles` ([`Config::outer_work`]).
    pub(crate) fn with_outer_work(self, cycles: u64) -> Self {
        Self { outer_work: u32::try_from(cycles / 1000).unwrap_or(u32::MAX), ..self }
    }

    /// [`Config::outer_work`] in cycles.
    pub(super) fn outer(self) -> u64 {
        u64::from(self.outer_work) * 1000
    }

    /// The same without context mixing.
    pub(crate) const fn without_cm(self) -> Self {
        Self { cm: false, ..self }
    }

    /// The same for new data that is text whatever its bytes look like.
    pub(crate) const fn as_text(self) -> Self {
        Self { text: true, ..self }
    }

    pub(crate) const fn with_text_order2(self) -> Self {
        Self {
            mixed_literals: true,
            text_order2: true,
            ..self
        }
    }

    /// Whether segments may code their literals with the mixed model: at the levels that
    /// allow it. It decodes slower, so the coding is kept only where smaller.
    pub(super) const fn mixes_literals(self) -> bool {
        self.mixed_literals && !self.greedy
    }

    /// Level 0's settings: the fastest level's with a one-way base index (encode 15% faster
    /// for 4% larger raw deltas on the text and data tuning lists).
    pub(crate) fn raw(self) -> Self {
        Self {
            base_ways: crate::tune::get("BWAYS", 1).max(1),
            raw_prices: crate::tune::get("RAWPRICE", 1) == 1,
            parse_work: RAW_WORK,
            ..self
        }
    }

    /// The same settings with only the base around the edits indexed.
    pub(crate) const fn near_only(self) -> Self {
        Self {
            far: false,
            suffix_array: false,
            ..self
        }
    }

    #[allow(clippy::too_many_lines)] // a table of settings
    pub(crate) fn level(level: u8) -> Self {
        let c = match level.clamp(1, MAX_LEVEL) {
            1 => Self {
                dense_stride: 4,
                far_stride: 16,
                margin: 1024,
                base_ways: 4,
                target_ways: 2,
                target_edge: 16,
                base_copy_edge: 16,
                suffix_array: false,
                text_suffix_array: false,
                sa_max_mib: SA_WHOLE_MIB,
                limited: DEFAULT_LIMITED,
                sa_side: 0,
                sa_steps: 0,
                nice: 64,
                all_lengths: 2,
                skip_after: 32,
                skip_max: usize::from(SKIP_MAX),
                random_skip_max: RANDOM_SKIP_MAX,
                greedy: true,
                raw_prices: false,
                fast: true,
                slowdown_price: FAST_SLOWDOWN_PRICE,
                slowdown_cap: SLOWDOWN_CAP,
                outer_work: 0,
                approx_priced: false,
                mixed_priced: false,
                price_joins: false,
                adaptive_prices: false,
                fast_slack: 25,
                fallback: false,
                lazy: true,
                separate_slack: 3,
                far: true,
                long: false,
                long_target: false,
                older_targets: false,
                index_shrink: 0,
                scan: true,
                approx_search: false,
                touch: true,
                mixed_literals: false,
                predicted_flags: false,
                follow: FOLLOW,
                race: false,
                small_binary_segments: true,
                text_segment_log: TEXT_SEGMENT_LOG,
                text_one_stream: false,
                binary_one_stream: false,
                binary_self_stream: false,
                text_order2: false,
                cm: cfg!(feature = "cm"),
                soft_sources: false,
                text: false,
                structured_nice: 0,
                text_window_prefix: false,
                binary_window_prefix: false,
                approximate_runs: 0,
                field_runs: 0,
                approx_parse: false,
                approx_copies: false,
                text_touch: false,
                good: 0,
                copy_price: 0,
                rep_enough: REP_ENOUGH,
                text_rep_enough: 0,
                target_back: false,
                words: false,
                word_parts: false,
                fast_trial: false,
                parse_work: GREEDY_WORK,
            },
            2 => Self {
                fast_slack: FAST_ALWAYS,
                copy_price: COPY_PRICE,
                rep_enough: 2 * REP_ENOUGH,
                text_suffix_array: crate::tune::get("TEXTSA", 1) == 1,
                binary_self_stream: false,
                binary_window_prefix: false,
                price_joins: false,
                ..Self::level(3)
            },
            3 => Self {
                binary_one_stream: false,
                binary_self_stream: BINARY_SELF_STREAM,
                fast: true,
                // The adaptive layout, decoding 1.4-1.8x more slowly, only where 3% smaller: at 1%
                // (the shared near-tie) 102 of 3,208 tuning text pairs came out 2-3% smaller and
                // decoded that much slower for -0.02..-0.07% in total; at the default level the
                // decode time counts more (user, 2026-11-02).
                fast_slack: 3,
                // Its decoding is slower (the adaptive layout at the fast levels decodes for speed).
                soft_sources: false,
                slowdown_price: SLOWDOWN_PRICE,
                slowdown_cap: SLOWDOWN_CAP,
                approx_priced: false,
                price_joins: crate::tune::get("PRICEJOIN", 1) == 1,
                older_targets: false,
                approx_search: false,
                small_binary_segments: true,
                approximate_runs: APPROXIMATE_RUN,
                field_runs: FIELD_RUN,
                text_window_prefix: crate::tune::get("WINPREFIX", 1) == 1,
                binary_window_prefix: true,
                text_touch: true,
                good: GOOD,
                text_rep_enough: TEXT_REP_ENOUGH,
                target_back: true,
                text_suffix_array: crate::tune::get("TEXTSA3", 1) == 1,
                // Searched only where the suffix array is built (text; see `Shared::new`).
                sa_side: 1,
                sa_steps: 8,
                parse_work: OPTIMAL_WORK,
                ..Self::level(4)
            },
            4 => Self {
                dense_stride: 1,
                far_stride: 2,
                margin: 4096,
                base_ways: 4,
                target_ways: 4,
                target_edge: usize::MAX / 4,
                base_copy_edge: 256,
                suffix_array: false,
                text_suffix_array: false,
                sa_max_mib: SA_WHOLE_MIB,
                limited: DEFAULT_LIMITED,
                sa_side: 0,
                sa_steps: 0,
                nice: 128,
                all_lengths: 128,
                skip_after: 256,
                skip_max: usize::from(SKIP_MAX),
                random_skip_max: SKIP_MAX,
                greedy: false,
                raw_prices: false,
                fast: false,
                adaptive_prices: false,
                fast_slack: 0,
                fallback: false,
                // From here on approximate copies and difference literals pay for their decoding
                // time as at level 3, within the level's cap (level 4: `Config::single`); without
                // the price only an accident of pruning kept the slowest out (LOG 2026-11-06 core
                // round 15).
                slowdown_price: SLOWDOWN_PRICE,
                slowdown_cap: LEVEL4_SLOWDOWN_CAP,
                outer_work: 0,
                approx_priced: true,
                mixed_priced: false,
                price_joins: false,
                lazy: false,
                separate_slack: 0,
                far: true,
                long: true,
                long_target: true,
                older_targets: true,
                index_shrink: 1,
                scan: false,
                approx_search: true,
                touch: false,
                mixed_literals: false,
                predicted_flags: false,
                follow: 0,
                race: false,
                small_binary_segments: false,
                text_segment_log: TEXT_SEGMENT_LOG,
                text_one_stream: false,
                binary_one_stream: BINARY_ONE_STREAM,
                // The whole of `Shared::one_stream`'s rule applies from here on.
                binary_self_stream: false,
                text_order2: false,
                cm: cfg!(feature = "cm"),
                soft_sources: crate::tune::get("SOFT", 1) == 1,
                text: false,
                structured_nice: 0,
                text_window_prefix: false,
                binary_window_prefix: false,
                approximate_runs: 0,
                field_runs: 0,
                approx_parse: false,
                approx_copies: false,
                text_touch: false,
                good: 0,
                copy_price: 0,
                rep_enough: REP_ENOUGH,
                text_rep_enough: 0,
                target_back: false,
                words: true,
                word_parts: false,
                fast_trial: false,
                parse_work: (0, 0),
            },
            5 => Self {
                slowdown_cap: SIZE_SLOWDOWN_CAP,
                suffix_array: true,
                far_stride: 1,
                base_copy_edge: usize::MAX / 4,
                sa_side: 4,
                sa_steps: 64,
                skip_after: 1024,
                index_shrink: 0,
                mixed_literals: true,
                predicted_flags: true,
                text_segment_log: TEXT_SEGMENT_LOG + 1,
                text_one_stream: crate::tune::get("ONESTREAM", 1) == 1,
                structured_nice: STRUCTURED_NICE,
                ..Self::level(4)
            },
            _ => Self {
                base_ways: 8,
                sa_side: 8,
                sa_steps: 128,
                nice: 256,
                slowdown_cap: SMALLEST_SLOWDOWN_CAP,
                ..Self::level(5)
            },
        };
        c.tuned()
    }

    /// Applies the `NDT_*` research overrides.
    fn tuned(self) -> Self {
        let mut c = self;
        let t = crate::tune::get;
        c.dense_stride = t("BSTRIDE", c.dense_stride).max(1);
        c.far_stride = t("FAR_STRIDE", c.far_stride).max(1);
        c.margin = t("MARGIN", c.margin);
        c.base_ways = t("BWAYS", c.base_ways).max(1);
        c.target_ways = t("TWAYS", c.target_ways).max(1);
        c.target_edge = t("TEDGE", c.target_edge);
        c.base_copy_edge = t("BASE_EDGE", c.base_copy_edge);
        c.suffix_array = t("SA", usize::from(c.suffix_array)) == 1;
        c.sa_max_mib = u16::try_from(t("SAMAX", c.sa_max()) >> 20).unwrap_or(u16::MAX);
        c.sa_side = t("SA_SIDE", c.sa_side);
        c.sa_steps = t("SA_STEPS", c.sa_steps);
        c.nice = t("NICE", c.nice).max(8);
        c.structured_nice = t("SNICE", c.structured_nice);
        c.all_lengths = t("ALL_LENGTHS", c.all_lengths);
        c.skip_after = t("SKIP_AFTER", c.skip_after);
        c.greedy = t("GREEDY", usize::from(c.greedy)) == 1;
        c.fast = t("FAST", usize::from(c.fast)) == 1;
        c.fast_slack = u16::try_from(t("FSLACK", c.fast_slack.into())).unwrap_or(FAST_ALWAYS);
        c.words = t("WORDS", usize::from(c.words)) == 1;
        c.slowdown_price = t("SLOWPRICE", c.slowdown_price);
        c.slowdown_cap = u16::try_from(t("SLOWCAP", c.slowdown_cap.into())).unwrap_or(u16::MAX);
        c.approx_priced = t("APXPRICED", usize::from(c.approx_priced)) == 1;
        c.mixed_priced = t("MIXPRICED", usize::from(c.mixed_priced)) == 1;
        c.price_joins = t("PRICEJOINS", usize::from(c.price_joins)) == 1;
        c.lazy = t("LAZY", usize::from(c.lazy)) == 1;
        c.separate_slack = u16::try_from(t("SLACK", c.separate_slack.into())).unwrap_or(u16::MAX);
        c.index_shrink = u8::try_from(t("SHRINK", c.index_shrink.into())).unwrap_or(0);
        c.long = t("LONG", usize::from(c.long)) == 1;
        c.long_target = t("LONG_TARGET", usize::from(c.long_target)) == 1;
        c.scan = t("SCAN", usize::from(c.scan)) == 1;
        c.touch = t("TOUCH", usize::from(c.touch)) == 1;
        c.mixed_literals = t("MIXLIT", usize::from(c.mixed_literals)) == 1;
        c.predicted_flags = t("PREDFLAGS", usize::from(c.predicted_flags)) == 1;
        c.follow = t("FOLLOW", c.follow);
        c.race = t("RACE", usize::from(c.race)) == 1;
        c.small_binary_segments = t("SMALLSEG", usize::from(c.small_binary_segments)) == 1;
        c.approximate_runs = t("APARSE", c.approximate_runs);
        c.field_runs = t("FRUN", c.field_runs);
        c.text_touch = t("TEXT_TOUCH", usize::from(c.text_touch)) == 1;
        c.good = t("GOOD", c.good);
        c.copy_price = u32::try_from(t("OPCOST", c.copy_price as usize)).unwrap_or(0);
        c.rep_enough = t("REPENOUGH", c.rep_enough);
        c.text_rep_enough = t("TREPENOUGH", c.text_rep_enough);
        c.target_back = t("TBACK", usize::from(c.target_back)) == 1;
        c.fast_trial = t("FASTTRIAL", usize::from(c.fast_trial)) == 1;
        c.older_targets = t("OLDER", usize::from(c.older_targets)) == 1;
        c.text_touch = t("TTOUCH", usize::from(c.text_touch)) == 1;
        c
    }

    /// Segments of binary data cover at least `1 << log` bytes: at the fastest level, twice
    /// that (see `SCAN_SEGMENT_GROWTH`).
    pub(super) const fn min_binary_segment_log(self, log: u32) -> u32 {
        if self.scan {
            log + SCAN_SEGMENT_GROWTH
        } else {
            log
        }
    }
}
