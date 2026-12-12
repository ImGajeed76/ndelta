//! What all windows and segments of one encode share ([`Shared`]): the indexes, the suffix
//! array, the plan of windows and threads, and coding each segment.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// How a segment's operations are coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Adaptive range coding with literals interleaved.
    Inline,
    /// Adaptive range coding of operations, literals in rANS blocks.
    Separated,
    /// Static tables in one rANS stream.
    Fast,
}

/// The suffix array of one base and new data, built by the first parse that asks for it and
/// lent to the others: the levels above the default also code the levels below them, each
/// with match structures of its own, and the array depends only on the data (level 5 on 2 KB
/// of text built it twice, 53% of the encode). Whether there is one is the chain's decision,
/// made before any body runs (`limit`, its own level's input limit), not the first asker's:
/// the bodies ask with different limits (level 3's text array the whole
/// [`crate::sa::MAX_INPUT`], levels 4-6 the input and a budget, [`Config::with_expansion`]),
/// and on several threads whichever asked first decided for all. The chain's level asks first
/// on one thread, so this is that thread's array.
pub(crate) struct SaCell {
    cell: crate::sync::Once<Option<crate::sa::SaIndex>>,
    limit: usize,
}

impl SaCell {
    pub(crate) const fn new(limit: usize) -> Self {
        Self { cell: crate::sync::Once::new(), limit }
    }
}

/// A parse's suffix array: its own, or one lent from a [`SaCell`].
enum Sa<'a> {
    Own(crate::sa::SaIndex),
    Lent(&'a crate::sa::SaIndex),
}

impl Sa<'_> {
    fn get(&self) -> &crate::sa::SaIndex {
        match self {
            Sa::Own(sa) => sa,
            Sa::Lent(sa) => sa,
        }
    }
}

/// The suffix array of `base` and `new`, from `cell` if given, without the new data's long
/// unchanged stretches ([`crate::sa::unchanged`], from the common prefix and suffix `edges`).
/// From `cell`, it is built over the cell's limit, not the caller's `max_input`.
fn suffix_array<'a>(base: &[u8], new: &[u8], edges: (usize, usize), cell: Option<&'a SaCell>, max_input: usize) -> Option<Sa<'a>> {
    let max_input = cell.map_or(max_input, |c| c.limit);
    let build = || {
        let left = if crate::tune::get("SAHELD", 1) == 1 { crate::sa::unchanged(base, new, edges, max_input) } else { Vec::new() };
        crate::sa::SaIndex::build(base, new, &left, max_input)
    };
    match cell {
        Some(cell) => cell.cell.get_or_init(build).as_ref().map(Sa::Lent),
        None => build().map(Sa::Own),
    }
}

/// Match structures over the base (and new data) shared by every segment of one encode.
pub(crate) struct Shared<'a> {
    base: &'a [u8],
    new_len: usize,
    /// New bytes between the common prefix and suffix, all of them if not known.
    changed: usize,
    base_index: BaseIndex,
    long_index: Option<LongIndex>,
    sa: Option<Sa<'a>>,
    cfg: Config,
    /// Whether the new data as a whole looks binary, at a level that scans binary data.
    binary: bool,
    /// Whether the new data as a whole looks like text (`None` without the new data).
    textual: Option<bool>,
    /// With a sparse shared index, the dense and sparse strides for the parsers' own.
    touch: Option<(usize, usize)>,
    /// If set, parses give up once they are clearly larger than `LAZY_INDEX_ACCEPT` bytes
    /// would allow, and set it.
    pub(super) abandon: Option<core::sync::atomic::AtomicBool>,
    /// Whether the level's cap refused an approximate candidate smaller than the coding it kept
    /// ([`Shared::over_cap`]).
    over_cap: core::sync::atomic::AtomicBool,
    /// Whether a lower level's body coded for a higher level ([`Config::fallback`]) kept the
    /// adaptive layout where its level's price would have refused it ([`Shared::unpriced`]).
    unpriced: core::sync::atomic::AtomicBool,
    /// Finished codings of the whole new data that the encoder set aside for another (the level
    /// 5 parse coded without the mixed literal models where the mixed coding was kept; the
    /// coding without approximate copies where those were kept): the level chain weighs them
    /// with the levels' bodies ([`Shared::take_alternatives`]).
    alternatives: crate::sync::Lock<Vec<SetAside>>,
    /// Whether the codings are set aside at all ([`Shared::keeping_alternatives`]).
    keep_alternatives: bool,
    /// Levels 4 and 5 (`Options::stretch_high`, hist H3): the stretch rule ([`Parser::dead_end`])
    /// in every body, with the long indexes and the suffix array consulted.
    stretch_high: bool,
    /// The level 0 coding of the fastest level's parse ([`Shared::encode_whole`]): a whole delta.
    raw_alternative: crate::sync::Lock<Option<Vec<u8>>>,
    /// Parses another body of the same encode may reuse ([`ParseMemo`]).
    memo: Option<&'a ParseMemo>,
    /// Bytes at the start and at the end of the new data that equal those of the base (0 if
    /// unknown).
    prefix: usize,
    suffix: usize,
    /// The file ranges of the base's x86-64 code (their [`crate::approx::zones`]): there
    /// approximate runs cost more than parsing, as approximate copies know its reference fields
    /// (Chrome L3 −3.3%, Arch binaries −0.35%).
    x86: Vec<(usize, usize)>,
    /// Where the targets of its references may lie ([`crate::filter::x86_target_end`]).
    x86_targets: usize,
    /// The widest step between positions the base index holds.
    index_step: usize,
    /// A stream's base window: what [`Shared::slide_to`] extends.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    slide: Option<Slide>,
    /// Threads the encode may use: a coding of all of the new data that runs alone (not of a
    /// segment) uses them.
    threads: usize,
}

/// A base window indexed as it slides: its span and bounds, the strides of the base and long
/// indexes, and the next position each would take.
#[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
#[derive(Clone, Copy)]
struct Slide {
    span: usize,
    lo: usize,
    hi: usize,
    dense: usize,
    long: usize,
    next_dense: usize,
    next_long: usize,
}

impl Slide {
    /// The window from `lo` to `hi`, its base index `dense` apart, as `build_in` filled it.
    fn new((lo, hi): (usize, usize), dense: usize, index_bits: u32) -> Self {
        // The first grid position past the last one each index took.
        let next = |stride: usize, len: usize| {
            let last = hi.saturating_sub(len);
            if last < lo { lo } else { lo + ((last - lo) / stride + 1) * stride }
        };
        let long = long_stride(hi - lo, index_bits);
        Self {
            span: hi - lo,
            lo,
            hi,
            dense,
            long,
            next_dense: next(dense, BASE_HASH_LEN),
            next_long: next(long, LONG_HASH_LEN),
        }
    }
}

impl<'a> Shared<'a> {
    /// Indexes `base`. With all of the new data at hand (`new`), the region around the edits
    /// is indexed densely and the suffix array is available; a stream of `new_len` bytes gets
    /// a uniformly sampled index.
    /// `edges` are the lengths of the common prefix and suffix of base and new, if known.
    pub(crate) fn build(
        base: &'a [u8],
        new: Option<&[u8]>,
        edges: Option<(usize, usize)>,
        new_len: usize,
        cfg: Config,
        threads: usize,
    ) -> Self {
        Self::build_in(base, new, edges, None, new_len, cfg, threads, None)
    }

    /// [`Shared::build`] with the suffix array, if one is needed, from `sa` (of `base` and
    /// `new`).
    pub(crate) fn build_sharing(
        base: &'a [u8],
        new: &[u8],
        edges: (usize, usize),
        cfg: Config,
        threads: usize,
        sa: &'a SaCell,
    ) -> Self {
        Self::build_in(base, Some(new), Some(edges), None, new.len(), cfg, threads, Some(sa))
    }

    /// A stream's index of only the base between `lo` and `hi` (indexed as densely as a base
    /// that long would be), so that its parses read no other part of the base: over all of
    /// a 20 GB base, checking candidates read pages from anywhere in it, and the encode spent
    /// 95% of its time in page faults. Copies keep their positions in the whole base.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn build_window(base: &'a [u8], (lo, hi): (usize, usize), new_len: usize, cfg: Config, threads: usize) -> Self {
        let cfg = Config { far: false, touch: false, text_touch: false, ..cfg };
        Self::build_in(base, None, None, Some((lo, hi.min(base.len()).max(lo))), new_len, cfg, threads, None)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // every field's initial value
    fn build_in(
        base: &'a [u8],
        new: Option<&[u8]>,
        edges: Option<(usize, usize)>,
        window: Option<(usize, usize)>,
        new_len: usize,
        cfg: Config,
        threads: usize,
        sa_cell: Option<&'a SaCell>,
    ) -> Self {
        // Without the edits' location (streaming), all of the base may have changed.
        let (lo, hi) = window.unwrap_or_else(|| edges.map_or((0, base.len()), |(prefix, suffix)| {
            let lo = prefix.saturating_sub(cfg.margin);
            (
                lo,
                (base.len() - suffix + cfg.margin).min(base.len()).max(lo),
            )
        }));
        let textual = new.map(|new| cfg.text || looks_textual(new));
        let cfg = if cfg.text_touch && textual == Some(true) {
            Config {
                touch: true,
                far_stride: TEXT_FAR_STRIDE,
                target_edge: TEXT_TARGET_EDGE,
                ..cfg
            }
        } else {
            cfg
        };
        let binary = cfg.scan && textual == Some(false);
        // Binary data changes all over: unless the base around the edits is much larger
        // than the new data (a slice of a large file), the scan's parsers would index most
        // of it anyway, and looking into two indexes made them slower (hb +11% time). Only
        // large bases gain, from building the dense parts on all threads.
        let touch = cfg.touch
            && cfg.far
            && base.len() >= TOUCH_MIN
            && (!binary || hi - lo > BINARY_TOUCH_RATIO * new_len || base.len() >= BINARY_TOUCH_MIN);
        let region = hi - lo;
        let (lo, hi) = if touch { (0, 0) } else { (lo, hi) };
        let scale = (window.map_or(base.len(), |(lo, hi)| hi - lo) >> (cfg.index_bits() + 1)).max(1);
        let (dense, far) = (cfg.dense_stride * scale, cfg.far_stride * scale);
        // At the fast levels, small edits in a large base index the rest of it more sparsely:
        // the far index cost more than the parse (1 MB changelog, 2 KB edit: level 0 encodes
        // in 140 µs, not 230, for a delta 5% larger).
        let far = if cfg.greedy && edges.is_some() {
            far.max(base.len() / (region.max(1) * crate::tune::get("FARREG", FAR_PER_REGION)))
        } else {
            far
        };
        let (span, first, last) = if cfg.far {
            (
                (hi - lo) / dense + (base.len() - (hi - lo)) / far,
                0,
                base.len().saturating_sub(BASE_HASH_LEN),
            )
        } else {
            ((hi - lo) / dense, lo, hi.saturating_sub(BASE_HASH_LEN))
        };
        // Tags pay where most candidates do not match and reading each misses the cache: in
        // binary data. Most of text's match their first bytes, and its parse is bound by
        // instructions, which tags only add (fair12-14 level 1, 23 pairs of mostly new text:
        // 1.4% more time; small edits: up to 10% more instructions, filling the index).
        // Not where the greedy parser takes binary data, which it looks up untagged
        // ([`Index::untagged_bucket_of`]): at the greedy levels binary data is scanned.
        let tags = textual == Some(false) && (cfg.scan || !cfg.greedy);
        let mut base_index = BaseIndex::with_tags(span >> cfg.index_shrink, cfg.base_ways, base.len(), tags, cfg.index_bits());
        let runs = if base.len() >= BASE_HASH_LEN {
            stepped_runs(first, last, (lo, hi), dense, far)
        } else {
            Vec::new()
        };
        base_index.fill(base, &runs, threads);
        // Small edits rarely need it; large changed regions do.
        let long_index = (cfg.long
            && base.len() >= LONG_HASH_LEN
            && (edges.is_none() || region >= LONG_MIN_REGION))
            .then(|| {
                let (lo, hi) = if cfg.far {
                    (0, base.len())
                } else {
                    (first, last)
                };
                let stride = long_stride(hi - lo, cfg.index_bits());
                let mut index = LongIndex::with_tags((hi - lo) / stride, 2, base.len(), tags, cfg.index_bits());
                let end = hi.min(base.len() - LONG_HASH_LEN);
                let count = if end < lo {
                    0
                } else {
                    (end - lo) / stride + 1
                };
                index.fill(base, &[(lo, stride, count)], threads);
                index
            });
        // Levels 2 and 3 search text with the suffix array too (`Config::text_suffix_array`).
        let text_sa = cfg.text_suffix_array && textual == Some(true);
        // Levels 4-6: the array only where enough of the new data is missing from the base.
        let missing_sa = crate::tune::get("SAMISS", SA_MISSING_PER_MILLE);
        let sa = new
            .filter(|_| cfg.suffix_array && missing_sa == 0)
            .and_then(|new| suffix_array(base, new, edges.unwrap_or((0, 0)), sa_cell, cfg.sa_max()));
        let shared = Self {
            base,
            new_len,
            changed: edges.map_or(new_len, |(prefix, suffix)| {
                new_len.saturating_sub(prefix + suffix)
            }),
            base_index,
            long_index,
            sa,
            cfg,
            binary,
            textual,
            touch: touch.then_some((dense, far)),
            abandon: None,
            over_cap: core::sync::atomic::AtomicBool::new(false),
            unpriced: core::sync::atomic::AtomicBool::new(false),
            alternatives: crate::sync::Lock::new(Vec::new()),
            keep_alternatives: false,
            stretch_high: false,
            raw_alternative: crate::sync::Lock::new(None),
            memo: None,
            prefix: edges.map_or(0, |(prefix, _)| prefix),
            suffix: edges.map_or(0, |(_, suffix)| suffix),
            x86: crate::approx::zones(&crate::filter::x86_code_ranges(base)),
            x86_targets: crate::filter::x86_target_end(base),
            index_step: if cfg.far { dense.max(far) } else { dense },
            slide: window.map(|window| Slide::new(window, dense, cfg.index_bits())),
            threads,
        };
        match new {
            Some(new) if text_sa => shared.with_text_sa(new, sa_cell),
            Some(new) if cfg.suffix_array && missing_sa > 0 => shared.with_missing_sa(new, sa_cell, missing_sa),
            _ => shared,
        }
    }

    /// Moves a stream's base window on to end at `hi`: the base up to there is indexed, and
    /// positions more than its span before it are no longer offered. Each base byte is
    /// indexed once as the window slides (rebuilding a 2 GiB window at every move was half of
    /// a 20 GB streamed encode).
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn slide_to(&mut self, hi: usize, threads: usize) {
        let Some(mut slide) = self.slide else { return };
        let hi = hi.min(self.base.len());
        if hi <= slide.hi {
            return;
        }
        let run = |next: usize, stride: usize, len: usize| {
            let last = hi.saturating_sub(len);
            let count = if last < next { 0 } else { (last - next) / stride + 1 };
            (next, stride, count)
        };
        let dense = run(slide.next_dense, slide.dense, BASE_HASH_LEN);
        self.base_index.fill(self.base, &[dense], threads);
        slide.next_dense += dense.2 * slide.dense;
        if let Some(long) = self.long_index.as_mut() {
            let more = run(slide.next_long, slide.long, LONG_HASH_LEN);
            long.fill(self.base, &[more], threads);
            slide.next_long += more.2 * slide.long;
        }
        slide.hi = hi;
        slide.lo = hi.saturating_sub(slide.span).max(slide.lo);
        self.base_index.set_low(slide.lo);
        if let Some(long) = self.long_index.as_mut() {
            long.set_low(slide.lo);
        }
        self.slide = Some(slide);
    }

    /// The base window a stream's index covers now, if it slides.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn window(&self) -> Option<(usize, usize)> {
        self.slide.map(|s| (s.lo, s.hi))
    }

    /// With the suffix array of levels 4-6 only where at least `per_mille` of the new data's
    /// samples are missing from the base ([`SA_MISSING_PER_MILLE`]), a sample found where the
    /// index holds a match of [`SA_MISSING_LEN`] bytes. Read as level 3's text array is decided
    /// ([`misses_reach`], which stops once the answer is known; [`Shared::missing_share`]'s
    /// reading, refined for repeats within the new data, took 3 M instructions on 4 KB of
    /// incompressible data, half its encode again). `NDT_SHAREPRINT=4` prints the decision.
    fn with_missing_sa(mut self, new: &[u8], cell: Option<&'a SaCell>, per_mille: usize) -> Self {
        let len = crate::tune::get("SAMISSLEN", SA_MISSING_LEN).max(UNMATCHED_LEN);
        let reaches = if len == UNMATCHED_LEN {
            self.missing_reaches_of(new, (per_mille, 1000))
        } else {
            let last = new.len().saturating_sub(len + self.index_step);
            let kept = |i| i + len <= self.prefix || i >= new.len() - self.suffix.min(new.len());
            misses_reach(last, (per_mille, 1000), kept, |i| {
                let want = &new[i..i + len];
                (0..self.index_step).any(|j| self.base_index.bucket(new, i + j).any(|p| p >= j && match_len(&self.base[p - j..], want) == len))
            })
        };
        if reaches {
            self.sa = suffix_array(self.base, new, (self.prefix, self.suffix), cell, self.cfg.sa_max());
        }
        #[cfg(ndelta_knobs)]
        if crate::tune::get("SHAREPRINT", 0) == 4 {
            std::eprintln!("NDTSAMISS {} {}", new.len(), self.sa.is_some());
        }
        self
    }

    /// With level 2's suffix array of text, only where much of the new text is new (the base
    /// misses many of its places): building the array over a large base cost seconds for small
    /// edits. Not for tables of numbers (`TEXT_SA_STRUCTURED`).
    fn with_text_sa(mut self, new: &[u8], cell: Option<&'a SaCell>) -> Self {
        if self.sa.is_none()
            && self.missing_reaches(new, TEXT_SA_UNMATCHED)
            && structured_share(new) < TEXT_SA_STRUCTURED
        {
            self.sa = suffix_array(self.base, new, (self.prefix, self.suffix), cell, self.cfg.sa_max());
        }
        self
    }

    /// Whether the parse of `new` prices literals with the mixed model: in heavily changed
    /// binary data, where literals are much of the delta. Where little changed, cheaper
    /// literals cost more in the approximate copies chained from the parse than they save.
    pub(super) fn parses_mixed(&self, cfg: Config, new: &[u8]) -> bool {
        // Text is priced with them only at level 6: at level 5 a parse priced for mixed
        // literals came out larger (fair5 data −1.15% without, an exchange-rate CSV 667,279 →
        // 644,959; fair4 source −0.40%; nothing larger).
        let textual = self.looks_textual(new);
        cfg.mixes_literals()
            && self.inline_models(cfg, new).mixed
            && ((cfg.text_order2 && textual)
                || (!textual
                    && self.unmatched_reaches(new, crate::tune::get("MIXPARSE", HEAVY_CHANGE_UNMATCHED))))
    }

    /// The models the parse of `new` prices and codes with.
    fn parse_models(&self, cfg: Config, new: &[u8]) -> InlineModels {
        InlineModels {
            mixed: self.parses_mixed(cfg, new),
            order2: self.parses_mixed(cfg, new) && self.inline_models(cfg, new).order2,
            cm: self.parses_mixed(cfg, new) && self.inline_models(cfg, new).cm,
            ..self.inline_models(cfg, new)
        }
    }

    /// The models inline codings of the segment `new` use: in heavily changed binary data,
    /// copy flags in contexts of binary bytes (not at the fastest level, whose coding is
    /// apart), and where the level allows, mixed literals, in text with order-2 contexts
    /// (level 5, text sample of 36 pairs −0.4%, new text −1.7%, decode 19% slower). Level 5
    /// mixes wherever that is smaller; level 4, the same parse without them, is the one that
    /// decodes faster (tuning text: 1,608 pairs, 877 smaller mixed, -0.8..-0.9% in total,
    /// decoded in ~1.6x the time).
    fn inline_models(&self, cfg: Config, new: &[u8]) -> InlineModels {
        let textual = self.looks_textual(new);
        let binary = !cfg.greedy && !textual;
        let mixed = !cfg.greedy && cfg.mixed_literals;
        InlineModels {
            mixed,
            order2: mixed && textual,
            binary: binary
                && self.unmatched_reaches(new, crate::tune::get("BINCTX", HEAVY_CHANGE_UNMATCHED)),
            exact_targets: !textual,
            predicted: cfg.predicted_flags,
            cm: mixed
                && cfg.text_order2
                && cfg.cm
                // Binary too (level 6: fonts −1.0…−1.8%, small executables −0.85%, images
                // −0.2%), wherever smaller: where the parse prices the mixed models it is not
                // weighed against its decoding time ([`Shared::code_ops_mixed`]).
                && (textual || crate::tune::get("CMBIN", 1) == 1)
                && crate::tune::get("CM", 1) == 1,
            words: cfg.words && textual,
            soft: !cfg.greedy && cfg.soft_sources,
        }
    }

    /// Whether at least `percent` percent of `UNMATCHED_SAMPLES` positions spread over `new`
    /// have next `UNMATCHED_LEN` bytes the base index finds nowhere in the base. Looked up at
    /// each sample's own position only, so where the index holds every 2nd or 8th base position
    /// it reads more than is really missing (see [`Self::missing_reaches`]), but it reads what the
    /// parse, searching the same index, will find: the binary gates do better on it (switched to
    /// a reading that looks around, 150 executable pairs at level 3: thresholds 40/30/20 +0.07/
    /// +0.13/+0.36% geo).
    fn unmatched_reaches(&self, new: &[u8], percent: usize) -> bool {
        let last = new.len().saturating_sub(UNMATCHED_LEN);
        misses_reach(last, (percent, 100), |_| false, |i| {
            self.base_index
                .bucket(new, i)
                .any(|p| match_len(&self.base[p..], &new[i..i + UNMATCHED_LEN]) == UNMATCHED_LEN)
        })
    }

    /// Whether at least `percent` percent of `UNMATCHED_SAMPLES` positions spread over `new`
    /// have next `UNMATCHED_LEN` bytes nowhere in the base: as `unmatched_reaches`, but
    /// samples in the common prefix and suffix count as found, and the others are also looked
    /// up from the next `index_step - 1` positions, so that an index of every `index_step`th
    /// base position finds them. (`unmatched_reaches` looks up each sample's own position in
    /// whatever the index holds: text's index of every 8th position at levels 2 and 3, or one
    /// of only the base around the edits, reported 11 MB of YAML with a 61-byte edit as 62–87%
    /// unmatched, and level 2 built the suffix array over all of it: 17 ms became 0.68 s.)
    fn missing_reaches(&self, new: &[u8], percent: usize) -> bool {
        self.missing_reaches_of(new, (percent, 100))
    }

    /// [`Shared::missing_reaches`] for `share` of every `of` samples.
    fn missing_reaches_of(&self, new: &[u8], share: (usize, usize)) -> bool {
        let last = new.len().saturating_sub(UNMATCHED_LEN + self.index_step);
        let kept = |i| i + UNMATCHED_LEN <= self.prefix || i >= new.len() - self.suffix.min(new.len());
        misses_reach(last, share, kept, |i| {
            let want = &new[i..i + UNMATCHED_LEN];
            (0..self.index_step).any(|j| {
                self.base_index.bucket(new, i + j).any(|p| {
                    p >= j && match_len(&self.base[p - j..], want) == UNMATCHED_LEN
                })
            })
        })
    }

    /// The share (per mille) of `UNMATCHED_SAMPLES` positions spread over `new` that the parse
    /// will find neither in the base nor in the new data before them. Samples in the common
    /// prefix and suffix count as found, and the others are looked up as in
    /// [`Shared::missing_reaches`]. Of those not found, at most `EXTEND_SAMPLES` spread over
    /// them are also looked up from their next `SHARE_LOOK` positions, so that an index of one
    /// way, whose buckets keep only the last of the base positions hashed to them, finds them
    /// as one of four ways does (level 0 read a CSV of 2.3 MB with light edits as 306 per mille
    /// unmatched from each sample's next 16 positions, 95 with four ways; from 256, 4 and 0),
    /// and where that leaves at least `REPEAT_MIN` per mille, those whose next `REPEAT_LEN`
    /// bytes occur earlier in `new` count as found ([`repeats_before`]); the share found among
    /// them is taken for all.
    pub(crate) fn missing_share(&self, new: &[u8], ask: impl FnOnce(usize) -> bool) -> usize {
        let step = self.index_step;
        let look = crate::tune::get("MISSLOOK", SHARE_LOOK).max(step);
        let repeat = crate::tune::get("MISSREP", REPEAT_LEN);
        let last = new.len().saturating_sub(UNMATCHED_LEN + look + repeat);
        let kept = |i| i + UNMATCHED_LEN <= self.prefix || i >= new.len() - self.suffix.min(new.len());
        let found = |i: usize, from: usize, to: usize| {
            let want = &new[i..i + UNMATCHED_LEN];
            (from..to).any(|j| {
                self.base_index.bucket(new, i + j).any(|p| p >= j && match_len(&self.base[p - j..], want) == UNMATCHED_LEN)
            })
        };
        let samples = (0..last).step_by((last / UNMATCHED_SAMPLES).max(1));
        let tried = samples.len();
        let missed: Vec<usize> = samples.filter(|&i| !kept(i) && !found(i, 0, step)).collect();
        let picked = missed.len().min(crate::tune::get("MISSEXT", EXTEND_SAMPLES).max(1));
        let still: Vec<usize> = (0..picked)
            .map(|k| missed[k * missed.len() / picked.max(1)])
            .filter(|&i| !found(i, step, look))
            .collect();
        let share = |left: usize| (missed.len() * left * 1000).checked_div(tried * picked).unwrap_or(0);
        if repeat == 0 || share(still.len()) < REPEAT_MIN || !ask(share(still.len())) {
            return share(still.len());
        }
        let repeated = repeats_before(new, &still, repeat);
        #[cfg(ndelta_knobs)]
        if crate::tune::get("SHAREPRINT", 0) == 3 {
            std::eprintln!("NDTREPEAT {} {} {}", new.len(), share(still.len()), share(repeated));
        }
        share(still.len() - repeated)
    }

    /// Windows, at most `threads`, that parsing the binary data `new` at the level pays for: one per
    /// [`crate::THREAD_WORK`] of its modelled one-thread work ([`Config::parse_work`]'s per-byte
    /// part), as text's ([`Shared::work_threads`]). Level 0 parses 0.17 ns a byte, so data up to
    /// about 47 MB is one window: the plan's 8 cut executables and fonts into windows 0.9-1.1%
    /// larger that saved a few milliseconds on 8 threads (core round 36). Research:
    /// `NDT_BINWORK=0` takes `threads`.
    pub(crate) fn binary_work_threads(&self, new: &[u8], threads: usize) -> usize {
        let (fixed, _) = self.cfg.parse_work;
        if threads < 2 || fixed == 0 || crate::tune::get("BINWORK", 1) == 0 {
            return threads;
        }
        let work = new.len() as u64 * fixed / 1000;
        usize::try_from(work / crate::THREAD_WORK as u64).unwrap_or(usize::MAX).clamp(1, threads)
    }

    /// Threads, at most `threads`, that parsing the text `new` at the level pays for: one per
    /// [`crate::THREAD_WORK`] of its modelled one-thread work ([`Config::parse_work`]). Each
    /// thread parses its windows apart, at a cost in size that light edits of large data do not
    /// pay for in time (fair12-14, new text >= 256 KB, level 1 on 8 threads: 12 of 440 pairs
    /// more than 5% larger than on one, which took 3-19 ms; 22 MB of JSON 6,333 -> 8,386 bytes).
    /// Also returns the sampled unmatched share (per mille, [`Shared::missing_share`]; 0 where
    /// not sampled).
    pub(crate) fn work_threads(&self, new: &[u8], threads: usize) -> (usize, usize) {
        let (fixed, missing) = self.cfg.parse_work;
        if threads < 2 || fixed == 0 || crate::tune::get("WORKTHREADS", 1) == 0 {
            return (threads, 0);
        }
        // Text below two of the smallest windows or segments is parsed as one stream anyway.
        let least = match self.parse_window() {
            0 => 1 << self.cfg.text_segment_log,
            window => window.min(1 << self.cfg.text_segment_log),
        };
        if new.len() < 2 * least {
            return (threads, 0);
        }
        let wanted = |share: usize| {
            let work = new.len() as u64 * (fixed + missing * share as u64) / 1000;
            usize::try_from(work / crate::THREAD_WORK as u64).unwrap_or(usize::MAX).clamp(1, threads)
        };
        // Repeats are looked for only where they can matter: where the share as read asks for
        // more than one thread (fewer unmatched samples cannot ask for more, and one thread
        // has no prefixed windows).
        let share = self.missing_share(new, |share| wanted(share) > 1);
        let wanted = wanted(share);
        #[cfg(ndelta_knobs)]
        if matches!(crate::tune::get("SHAREPRINT", 0), 1 | 3) {
            std::eprintln!("NDTSHARE {} {share} {wanted}", new.len());
        }
        (wanted, share)
    }

    /// Whether parsing windows of `window` bytes of text `len` bytes long, `share` per mille of
    /// it unmatched ([`Shared::missing_share`]), each indexing the new data before it
    /// ([`Shared::parse_after`]), does at least twice the modelled work in each window's parse
    /// ([`Config::parse_work`]) as in its prefill (`PREFILL_WORK` a position): a 7.7 MB JSON
    /// changed in 6% of its samples took longer on two threads so than on one.
    pub(crate) fn prefix_pays(&self, len: usize, window: usize, share: usize) -> bool {
        let (fixed, missing) = self.cfg.parse_work;
        let parse = window as u64 * (fixed + missing * share as u64) / 1000;
        let (positions, per) = if self.cfg.greedy {
            (GREEDY_PREFIX + (len / 2 / GREEDY_FAR_STRIDE).min(GREEDY_FAR_POSITIONS), GREEDY_PREFILL_WORK)
        } else {
            ((len / 2).min(WINDOW_PREFIX), PREFILL_WORK)
        };
        let pays = parse >= 2 * per * positions as u64;
        #[cfg(ndelta_knobs)]
        if crate::tune::get("SHAREPRINT", 0) == 3 {
            std::eprintln!("NDTPREFIX {len} {window} {share} {parse} {positions} {pays}");
        }
        match crate::tune::get("PREFIXPAYS", 2) {
            0 => false,
            1 => true,
            _ => pays,
        }
    }

    /// The smallest windows text the level would parse as one stream is parsed in on all
    /// threads instead (0: none): levels 0-3 (research `NDT_PARSEWIN`, log2; 0 off). At levels
    /// 2-3 larger ones where these do not pay for their prefill ([`Shared::windows_grow`]); the
    /// floor bounds a window parser's set-up only. With 1 MiB, text under 2 MiB was parsed on
    /// one thread at any thread count (an 826 KB heavily changed source file took 2.1 G
    /// instructions at level 3). Levels 0-1 keep 1 MiB: their parse is cheap, and with 128 KiB
    /// short encodes (7-30 ms) took up to 1.4x as long on two threads, at +25-40% CPU.
    pub(crate) fn parse_window(&self) -> usize {
        let fast = self.cfg.fast && (self.cfg.greedy || self.cfg.text_window_prefix);
        let floor = if self.cfg.greedy { GREEDY_PARSE_WINDOW_LOG } else { MIN_PARSE_WINDOW_LOG };
        match crate::tune::get("PARSEWIN", floor) {
            0 => 0,
            _ if !fast => 0,
            log => 1 << log,
        }
    }

    /// Whether prefixed windows that do not pay for their prefill are made larger (levels 2-3)
    /// rather than given up (levels 0-1).
    pub(crate) const fn windows_grow(&self) -> bool {
        !self.cfg.greedy
    }

    /// Whether windows see the data before them (see `Config::text_window_prefix`).
    pub(crate) const fn text_window_prefix(&self) -> bool {
        self.cfg.text_window_prefix && !self.cfg.greedy && !self.cfg.scan
    }

    /// Whether binary windows see the data before them (`Config::binary_window_prefix`).
    pub(crate) const fn binary_window_prefix(&self) -> bool {
        self.cfg.binary_window_prefix && self.text_window_prefix()
    }

    /// Whether `new` is parsed as one stream: text where the level says so, and at that level
    /// also binary data up to `ONE_STREAM_MAX` whose windows of `segment` bytes, parsed apart,
    /// could not copy from each other: data the base finds little of (at least
    /// `ONE_STREAM_UNMATCHED`% of its samples; a 8.7 MB CJK font after a rebuild: 3,859,991
    /// bytes in segments, 3,226,112 as one stream; xz -9e 3,282,464), or that repeats itself
    /// across windows (at least `ONE_STREAM_SELF`% of samples found before their window: a
    /// 25.6 MB CJK font 66% unmatched, 13% self-repeating, 5,917,855 → 5,065,660 bytes, brotli
    /// -D 5,335,708; PNG pixels and PDFs 35–93%, 2–35% smaller), except executables: they
    /// repeat themselves across windows at 10–17% (protoc for macOS 23–34%) and were 0.92–2.6x
    /// the size as one stream on 106 matrix and held-out pairs, 1.03x at the median, parsed on
    /// one thread in 2.5x the encode time. From level 4 on also binary data in at most
    /// `SEGMENTS_PER_THREAD` segments, which decode on one thread anyway (see
    /// `Config::binary_one_stream`: a 6 MB CFF font adding 10,000 glyphs, 1,926,684 bytes in
    /// segments at level 5, 1,728,184 as one stream, brotli -D 1,811,426). At level 3 the
    /// self-repeating part only, up to `SELF_STREAM_MAX` (see `Config::binary_self_stream`:
    /// PNG screenshots' repeating rows). Both are coded both ways.
    pub(crate) fn one_stream(&self, new: &[u8], textual: bool, segment: usize) -> bool {
        if textual {
            return self.cfg.text_one_stream;
        }
        let joined = match crate::tune::get("BINJOIN", 2) {
            0 => false,
            1 => true,
            _ => self.cfg.binary_one_stream,
        };
        let repeats = match crate::tune::get("SELFSTREAM", 2) {
            0 => false,
            1 => true,
            _ => self.cfg.binary_self_stream,
        };
        new.len() <= self.cfg.stream_maxima().0
            && (joined && crate::decodes_on_one_thread(new, segment)
                || repeats
                    && new.len() <= self.cfg.stream_maxima().1
                    && !crate::filter::executable(new)
                    && self_share(new, segment) >= ONE_STREAM_SELF
                || self.cfg.text_one_stream
                    && (self.unmatched_reaches(new, ONE_STREAM_UNMATCHED)
                        || !crate::filter::executable(new)
                            && self_share(new, segment) >= ONE_STREAM_SELF))
    }

    /// The smallest segment size of binary data, from the usual `1 << log`.
    pub(crate) const fn min_binary_segment_log(&self, log: u32) -> u32 {
        self.cfg.min_binary_segment_log(log)
    }

    /// The smallest text segment (see `Config::text_segment_log`).
    pub(crate) const fn text_segment_log(&self) -> u32 {
        self.cfg.text_segment_log
    }

    /// Whether binary data takes the smallest segments (see `Config::small_binary_segments`).
    pub(crate) const fn small_binary_segments(&self) -> bool {
        self.cfg.small_binary_segments
    }

    /// A base position to start the cursor at for the segment `window`, which begins at
    /// `start` in the new data: on the diagonal of the common prefix or suffix, where its first
    /// bytes occur in the base (the proportional position if it matches further), or the
    /// proportional position.
    pub(crate) fn cursor_for(&self, window: &[u8], start: usize) -> usize {
        // In the common prefix or suffix, its diagonal: an edit near the end of a large file
        // left the windows before it to the index, which the fast levels keep sparse there
        // (5.7 MB of JSON at level 1: 96 bytes on one thread, 600 on two to 32).
        if start < self.prefix.max(1) {
            return start;
        }
        if self.suffix > 0 && start >= self.new_len.saturating_sub(self.suffix) {
            return start + self.base.len() - self.new_len;
        }
        let rest = &window[..4096.min(window.len())];
        let scaled = usize::try_from(u128::from(start as u64) * self.base.len() as u128 / self.new_len.max(1) as u128).unwrap_or(0);
        let found = if rest.len() >= BASE_HASH_LEN {
            self.base_index
                .bucket(window, 0)
                .map(|p| (match_len(&self.base[p..], rest), p))
                .max()
                .filter(|&(len, _)| len >= MIN_BASE_COPY)
        } else {
            None
        };
        // The proportional position where it matches further: unchanged data stays where it was,
        // which the sparse index of a large base often does not find (a 680 MB stored zip whose
        // tar changed, level 1: 819,642 -> 122,180 bytes).
        match found {
            Some((len, p)) if self.base.get(scaled..).is_none_or(|b| match_len(b, rest) <= len) => p,
            _ => scaled,
        }
    }

    /// Positions the target index of a segment of `len` bytes is sized for.
    fn target_span(&self, cfg: Config, len: usize) -> usize {
        let indexed = if cfg.target_edge > len {
            len
        } else {
            (len / TARGET_SPAN_DIV).max((len / 4).min(TARGET_SPAN_SMALL))
        };
        indexed.min(self.changed + TARGET_SPAN_SLACK)
    }

    /// The base index's step for [`Parser::dead_end`], 0 where the level parses greedily or scans,
    /// and under level 6 ([`Config::approx_priced`] or [`Config::fallback`] without
    /// [`Shared::stretch_high`]): there its own trials made a lost copy cost a package's delta
    /// 2.7%. At levels 4 and 5 the rule runs in every body, consulting the indexes their parse
    /// also searches (hist H3: 57 packages encode 0.80x for +0.014% size at the median, +0.19%
    /// at worst; text, fonts and Office identical). Research `NDT_STRETCH=0`: never; `2`:
    /// everywhere, level 6 too.
    fn stretch_step(&self, cfg: Config) -> usize {
        let on = match crate::tune::get("STRETCH", 1) {
            0 => false,
            1 => self.stretch_high || !cfg.approx_priced && !cfg.fallback,
            _ => true,
        };
        if cfg.greedy || cfg.scan || !on { 0 } else { self.index_step.max(1) }
    }

    /// The optimal or greedy parser for the segment `new`, which begins at `start` in the new
    /// data, with the base cursor starting at `cursor`.
    fn parser<'s>(&'s self, new: &'s [u8], start: usize, cursor: usize, cfg: Config) -> Parser<'s> {
        let base = self.base;
        let target_span = self.target_span(cfg, new.len());
        let coder = (!cfg.fast_prices()).then(|| {
            let models = self.parse_models(cfg, new);
            let mut c = Box::new(Coder {
                model: PricedModel::new(),
                enc: Encoder::new(inline_header(models, 16 + new.len() / 8)),
            });
            c.model.set_up(models, base, new.len());
            if !cfg.greedy {
                c.model.seed_encoder_literals(base);
            }
            c
        });
        Parser {
            base,
            new,
            coder,
            dead: (self.stretch_step(cfg), 1 << crate::tune::get("STRETCHLOG", STRETCH_LOG), Vec::new(), crate::tune::get("STRETCHALL", usize::from(self.stretch_high)) == 1),
            st: State::at(cursor),
            base_index: &self.base_index,
            long_index: self.long_index.as_ref(),
            // Machine code repeats few strings at many places: one way finds as much.
            target_index: TargetIndex::new(
                target_span,
                if cfg.scan { 1 } else { cfg.target_ways },
                new.len(),
                cfg.index_bits(),
            ),
            long_target: cfg
                .long_target
                .then(|| Index::new(target_span, LONG_TARGET_WAYS, new.len(), cfg.index_bits())),
            costs: Vec::new(),
            links: Vec::new(),
            states: Vec::new(),
            cands: Vec::new(),
            runs: Default::default(),
            path: Vec::new(),
            sa: self.sa.as_ref().map(Sa::get),
            sa_buf: core::cell::RefCell::new(Vec::new()),
            cfg,
            misses: 0,
            returns: (1, 1),
            block_start: 0,
            ops: Vec::new(),
            offset: start,
            full_len: self.new_len,
            abandon: self.abandon.as_ref(),
            prefix: self.prefix,
            suffix: self.suffix,
            near: self
                .touch
                .map(|(dense, far)| Near::new(base, dense, far, self.changed.min(new.len()), self.base_index.tagged())),
            approx_min: 0,
            inexact: false,
            followed: false,
            approx_checked: (usize::MAX, 0),
            op_cost: cfg.copy_price,
            rep_enough: cfg.rep_enough,
            code: &self.x86,
            targets: self.x86_targets,
            image: if crate::tune::get("PTRRUN", 1) == 1 {
                crate::filter::pe_image(self.base).unwrap_or((0, 0))
            } else {
                (0, 0)
            },
            field_min: if self.x86.is_empty() { 0 } else { cfg.field_runs },
            good: if self.new_len <= GOOD_MAX_LEN && self.looks_textual(new) {
                cfg.good
            } else {
                0
            },
            begin: 0,
            words: Vec::new(),
            dict: cfg.words && self.looks_textual(new),
        }
    }

    /// Encodes the segment `new`, which begins at `start` in the new data, on its own, with
    /// the base cursor starting at `cursor`.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn encode_segment(
        &self,
        new: &[u8],
        start: usize,
        cursor: usize,
    ) -> (Vec<u8>, Layout) {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, start, cursor);
        if self.abandoned() {
            return (Vec::new(), Layout::Fast);
        }
        self.code_ops(new, &ops, cursor, cfg, inline, true)
    }

    /// [`Shared::encode_segment`] of all of `new`, the same coding, with its modelled decoding
    /// time (beyond the delta's start), by which the bodies of the levels below are weighed
    /// ([`Config::chosen_body`]; research `NDT_BODYCAP=0`: no time, no extra work).
    pub(crate) fn encode_whole(&self, new: &[u8]) -> Coding {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, 0, 0);
        if self.abandoned() {
            return ((Vec::new(), Layout::Fast), None);
        }
        let priced = crate::tune::get("BODYCAP", 1) != 0;
        let (coding, timed) = self.code_ops_priced(new, &ops, 0, cfg, inline, (true, priced), self.threads);
        // The fastest level's parse of binary data written as level 0 writes its own: the fast
        // layout's static tables cost more than they save on small deltas and on literals that
        // do not compress (fonts' small edits: 61 bytes where level 0 writes 27). Only where it
        // can be smaller: its operations' lengths and literal bytes, a bound below its size,
        // under this coding's (writing it compares every copied byte with the base). Not text:
        // never smaller there (300 tuning pairs). Research (an option with an encode cost: fonts
        // +2.7% at level 1): `NDT_KEEPRAW=1`.
        if self.keep_alternatives && cfg.greedy && !self.looks_textual(new) && crate::tune::get("KEEPRAW", 0) == 1 {
            let least: usize = 2 + ops.iter().map(|&(src, len)| crate::raw::op_len(len) + if src.is_none() { len } else { 0 }).sum::<usize>();
            if least < coding.0.len() {
                let raw = crate::raw::encode(self.base, new, &[(0, plain_ops(ops.clone()))], (self.prefix, self.suffix));
                *self.raw_alternative.lock() = Some(raw);
            }
        }
        // The coding without its approximate copies (faster, larger) is a finished delta too:
        // the level chain keeps it where its cap refuses this one for a faster lower body.
        if let Some(Timed { without: Some(without), .. }) = &timed
            && self.keep_alternatives
            && crate::tune::get("KEEPWITHOUT", 1) == 1
        {
            #[allow(clippy::disallowed_methods)] // a few alternatives a body
            self.alternatives.lock().push(without.clone());
        }
        (coding, timed.map(|t| t.time))
    }

    /// [`Shared::encode_segment`] and its modelled decoding time (beyond the delta's start)
    /// where the level prices joining.
    pub(crate) fn encode_segment_timed(&self, new: &[u8], start: usize, cursor: usize) -> Coding {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, start, cursor);
        if self.abandoned() {
            return ((Vec::new(), Layout::Fast), None);
        }
        let (coding, timed) = self.code_ops_priced(new, &ops, cursor, cfg, inline, (true, cfg.price_joins), self.threads);
        (coding, timed.map(|t| t.time))
    }

    /// Makes parses give up once they hold more than `ABANDON_OPS` operations or
    /// `ABANDON_LITERALS` literals: for a first, near-only try whose result is kept only if
    /// tiny.
    pub(crate) fn with_abandon(mut self) -> Self {
        self.abandon = Some(core::sync::atomic::AtomicBool::new(false));
        self
    }

    /// Whether the level's cap refused an approximate coding smaller than the one kept, for
    /// its decoding time: where the level codes only its own body, the level below's is then
    /// coded too (`encode_at_least_as_small`).
    pub(crate) fn over_cap(&self) -> bool {
        self.over_cap.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Whether this body, coded for a higher level ([`Config::fallback`]), kept a layout its own
    /// level's price refuses: then it is not the delta its level keeps, which a higher level
    /// never refuses for its decoding time ([`Config::chosen_body_with`]).
    pub(crate) fn unpriced(&self) -> bool {
        self.unpriced.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a parse gave up (see [`Shared::with_abandon`]).
    pub(crate) fn abandoned(&self) -> bool {
        self.abandon
            .as_ref()
            .is_some_and(|a| a.load(core::sync::atomic::Ordering::Relaxed))
    }

    /// [`looks_textual`] for `new` if known already.
    fn known_textual(&self, new: &[u8]) -> Option<bool> {
        if self.cfg.text {
            return Some(true);
        }
        self.textual.filter(|_| new.len() == self.new_len)
    }

    /// [`looks_textual`] for `new`, a segment of the new data, known already if it is all
    /// of it.
    pub(crate) fn looks_textual(&self, new: &[u8]) -> bool {
        match self.textual {
            Some(textual) if new.len() == self.new_len => textual,
            _ => self.cfg.text || looks_textual(new),
        }
    }

    /// The settings for `new`: the static tables were fitted to text; on machine code and
    /// other binary data they misprice the parse, so that is priced with the adaptive model.
    fn config_for(&self, new: &[u8]) -> Config {
        let mut cfg = self.cfg;
        if (cfg.fast || cfg.long_target) && !cfg.greedy && !self.looks_textual(new) {
            cfg.fast = false;
            // Machine code repeats few long strings, and the index slowed its parse by 15-20%.
            cfg.long_target = false;
        }
        // The adaptive prices of binary data need no copy surcharge (level 2 bigcorpus
        // binaries +1.15% with it, fonts +0.94%).
        if !self.looks_textual(new) {
            cfg.copy_price = 0;
        }
        // Text, not the text-like stretches of binary data (string tables; 11 of 30 executable
        // pairs at level 3 changed, +0.05% in total).
        if self.looks_textual(new) && self.textual != Some(false) {
            if cfg.text_rep_enough > 0 {
                cfg.rep_enough = cfg.text_rep_enough;
            }
        } else {
            cfg.target_back = false;
        }
        // In binary data, text-like segments (string tables, scripts) are scanned too: the
        // text parse took twice as long, for 1% less.
        cfg.scan = cfg.scan && (self.binary || !self.looks_textual(new));
        // Binary data that the base matches nowhere and that looks random (compressed or
        // encrypted): the optimal parse searched at every position, as chance matches of the
        // repeats reset its skipping (50 MB of random data at level 3: 2.3 s on 8 threads,
        // 15.8 s on one). Level 5 parses such data up to `RANDOM_PARSED_MAX` anyway: it
        // keeps a few percent of structure (a PNG of level 9 deflate output 5% smaller).
        if !cfg.greedy
            && !cfg.scan
            && (!cfg.mixes_literals() || new.len() > cfg.stream_maxima().2)
            && !self.looks_textual(new)
            && self.unmatched_reaches(new, crate::tune::get("UNMATCHEDGREEDY", UNMATCHED_GREEDY))
            && looks_random(new)
        {
            cfg.scan = true;
        }
        if usize::from(cfg.random_skip_max) != cfg.skip_max && self.new_len >= RANDOM_SKIP_MIN && !self.looks_textual(new) && looks_random(new) {
            cfg.skip_max = usize::from(cfg.random_skip_max);
        }
        if cfg.structured_nice > cfg.nice
            && self.looks_textual(new)
            && structured_share(new) >= STRUCTURED_SHARE
        {
            cfg.nice = cfg.structured_nice;
        }
        cfg
    }

    /// Parses `new` (output position `start`, starting cursor `cursor`): its operations, the
    /// settings used, and the inline coding of them if the parser produced it as it went.
    /// The operations of one parse of all of `new` from base cursor `cursor`, for level 0.
    pub(crate) fn raw_ops(&self, new: &[u8], start: usize, cursor: usize) -> Ops {
        plain_ops(self.parse(new, start, cursor).0)
    }

    /// The optimal parse of `upto[begin..]`, copying also from `upto[..begin]` (the window
    /// just before, `WINDOW_PREFIX` bytes of it, indexed first, and sparsely what is before
    /// that). Positions are those of `upto`.
    fn parse_after(&self, upto: &[u8], begin: usize, cursor: usize) -> (Ops, Config) {
        let cfg = self.config_for(&upto[begin..]);
        #[cfg(ndelta_research)]
        if crate::sync::env("NDPREFIX") {
            eprintln!("parse_after: {begin}..{} scan {} greedy {}", upto.len(), cfg.scan, cfg.greedy);
        }
        // The scan starts at the beginning of its data: a window it parses (binary or
        // random-looking) does without the data before it.
        if cfg.scan || (cfg.greedy && crate::tune::get("GREEDYAFTER", 1) == 0) {
            let (ops, cfg, _) = self.parse(&upto[begin..], begin, cursor);
            return (ops, cfg);
        }
        let mut parser = self.parser(upto, 0, cursor, cfg);
        parser.begin = begin;
        if cfg.greedy {
            // The greedy parser's target index holds every position it passed; the window's
            // holds the new data just before it too.
            let near = begin.saturating_sub(crate::tune::get("GREEDYPREFIX", GREEDY_PREFIX));
            let stride = (near / GREEDY_FAR_POSITIONS).max(crate::tune::get("GREEDYFAR", GREEDY_FAR_STRIDE).max(1));
            for p in (0..near).step_by(stride) {
                parser.target_index.insert(upto, p);
            }
            for p in near..begin {
                parser.target_index.insert(upto, p);
            }
            parser.run();
            parser.give_model();
            return (core::mem::take(&mut parser.ops), cfg);
        }
        // As the window's own parse: without them the prefixed windows of heavily changed
        // ARM64 programs came out 9-13% larger than their segments and never won.
        if self.approximate_runs(&upto[begin..], cfg) {
            parser.approx_min = cfg.approximate_runs;
        }
        // The new data before that, sparsely, in the long-string index: repeats further back
        // (a 49 MB JSON from a 3 MB one: −10%).
        let near = begin.saturating_sub(WINDOW_PREFIX);
        let stride = (near / FAR_PREFIX_POSITIONS).max(FAR_PREFIX_STRIDE);
        if let Some(t) = parser.long_target.as_mut() {
            for p in (0..near).step_by(stride) {
                t.insert(upto, p);
            }
        }
        // The new data just before: every position in the target index, every `LONG_STRIDE`th
        // in the long-string one, as the base's long index has them. That index only has to
        // find long repeats the short one loses among common strings, and indexing all of them
        // was most of the prefill (fair12-14 text of 2-22 MB, prefixed windows forced at levels
        // 2-3 on two threads, 197 parses: 22% fewer instructions where under a tenth of the
        // samples are unmatched, 3.5% above; sizes median 1.0000, p10-p90 0.997-1.002).
        for p in near..begin {
            parser.target_index.insert(upto, p);
        }
        if let Some(t) = parser.long_target.as_mut() {
            for p in (near..begin).step_by(LONG_STRIDE) {
                t.insert(upto, p);
            }
        }
        parser.run();
        parser.give_model();
        let mut cfg = cfg;
        cfg.approx_parse = parser.inexact;
        cfg.approx_copies = parser.followed;
        (core::mem::take(&mut parser.ops), cfg)
    }

    /// Whether the parse of `new` with `cfg` takes approximate runs: heavily changed binary
    /// data, where they spare the parse most of the work.
    fn approximate_runs(&self, new: &[u8], cfg: Config) -> bool {
        cfg.approximate_runs > 0
            && !cfg.fast
            && !cfg.greedy
            && !cfg.scan
            && self.x86.is_empty()
            && !self.looks_textual(new)
            && self.unmatched_reaches(new, HEAVY_CHANGE_UNMATCHED)
    }

    fn parse(&self, new: &[u8], start: usize, cursor: usize) -> (Ops, Config, Option<Vec<u8>>) {
        let cfg = self.config_for(new);
        let Some(memo) = self.memo else { return self.parse_with(new, start, cursor, cfg) };
        let key = ParseKey::of(self, cfg, new, start, cursor);
        if let Some((ops, (inexact, followed), inline)) = memo.find(&key) {
            return (ops, Config { approx_parse: inexact, approx_copies: followed, ..cfg }, inline);
        }
        let parsed = self.parse_with(new, start, cursor, cfg);
        if !self.abandoned() {
            memo.keep(&key, &parsed);
        }
        parsed
    }

    /// [`Shared::parse`] itself, at `cfg` ([`Shared::config_for`]).
    fn parse_with(&self, new: &[u8], start: usize, cursor: usize, mut cfg: Config) -> (Ops, Config, Option<Vec<u8>>) {
        let mut parser = self.parser(new, start, cursor, cfg);
        if self.approximate_runs(new, cfg) {
            parser.approx_min = cfg.approximate_runs;
        }
        #[cfg(ndelta_research)]
        let _ = crate::rc::cost::take();
        parser.run();
        #[cfg(ndelta_research)]
        if crate::sync::env("NDCOST") {
            let b = crate::rc::cost::take();
            eprintln!(
                "cost bytes: copy flags {:.0} source {:.0} distances {:.0} lengths {:.0} literals {:.0}",
                b[0] / 8.0, b[1] / 8.0, b[2] / 8.0, b[3] / 8.0, b[4] / 8.0
            );
        }
        cfg.approx_parse = parser.inexact;
        cfg.approx_copies = parser.followed;
        #[cfg(ndelta_research)]
        if crate::sync::env("NDTRAIN") {
            let mut probs = Vec::new();
            if let Some(c) = parser.coder.as_deref_mut() {
                #[allow(clippy::disallowed_methods)] // research builds only: one a probability of a model
                c.model.visit(&mut |p| probs.push(*p));
            }
            stats::record_probs(&probs);
        }
        let ops = core::mem::take(&mut parser.ops);
        #[cfg(ndelta_research)]
        if crate::sync::env("NDOPS") {
            stats::dump_ops(new, &ops, cursor);
        }
        // The greedy parser and those priced with the static tables do not code as they go.
        let header = inline_header(self.parse_models(cfg, new), 0).len();
        let inline = parser.coder.take().and_then(|mut c| {
            if lent() {
                give_lit(c.model.take_lit());
            }
            (!cfg.greedy && !cfg.approx_parse).then(|| c.enc.finish(header))
        });
        #[cfg(ndelta_research)]
        if crate::sync::env("NDSPLIT") && !cfg.approx_parse {
            let (a, b) = split_sizes(self.base, new, &ops, cursor, self.parse_models(cfg, new));
            eprintln!("split: inline {} ops {a} literals {b} = {}", inline.as_ref().map_or(0, Vec::len), a + b);
        }
        (ops, cfg, inline)
    }

    /// Parses the windows of `new` that start at `starts` in parallel, then codes them both
    /// as independent segments and as one stream, whose model keeps learning across them. The
    /// stream skips approximate copies: racing their variants over all of the data on one
    /// thread cost a third more encode time.
    pub(crate) fn encode_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
    ) -> Windows {
        let (separate, first) = self.encode_separate_windows(new, starts, cursors, threads);
        let segmented: usize = separate.segments.iter().map(|s| s.0.len()).sum();
        let (joined_time, segments_time) = separate.times;
        let parallel = starts.len() > crate::SEGMENTS_PER_THREAD;
        let (wj, ws) = self.join_weights(new, joined_time, segments_time, parallel);
        let (apart, apart_time) = if separate.joined.0.len() as u128 * wj <= segmented as u128 * ws {
            (separate.joined.0.len(), joined_time)
        } else {
            (segmented, segments_time)
        };
        // Small edits gain nothing from it: only where much of the new data is new.
        if !self.text_window_prefix()
            || separate.segments.is_empty()
            || crate::times(apart, PREFIX_NEW_SHARE) < new.len() as u64
        {
            return separate;
        }
        // The first window sees no data before it: its parse apart is the same.
        let kept = [first.as_ref().map(|(ops, cfg)| (ops, *cfg))];
        let Some((joined, time)) = self.prefixed_windows(new, starts, cursors, threads, &kept) else {
            return Windows {
                joined: (Vec::new(), Layout::Fast),
                segments: Vec::new(),
                times: (None, None),
            };
        };
        #[cfg(ndelta_research)]
        if crate::sync::env("NDPREFIX") {
            eprintln!("prefix: apart {apart} with prefix {}", joined.0.len());
        }
        // It decodes on one thread: kept only where much smaller, unless the windows
        // apart would decode on one thread too.
        let gain = if starts.len() <= crate::SEGMENTS_PER_THREAD { 100 } else { PREFIX_GAIN };
        let (wp, wa) = self.join_weights(new, time, apart_time, parallel);
        if u128::from(crate::times(joined.0.len(), 100)) * wp <= u128::from(crate::times(apart, gain)) * wa {
            return Windows {
                joined,
                segments: Vec::new(),
                times: (time, None),
            };
        }
        separate
    }

    /// Weights for a joined stream's size (decoding in `joined` modelled cycles beyond the
    /// delta's start) and that of the segments it replaces (in `segments`) where the level
    /// prices joining (`Config::price_joins`): as every other level 3 choice, each size times
    /// `1 + (s - 1) / slowdown_price`, `s` its slowdown over the faster one; else (or without
    /// both times) the sizes alone. Segments that decode on several threads (`parallel`) are
    /// not charged for their time: only a joined stream decoding more slowly pays.
    #[cfg_attr(ndelta_knobs, track_caller)]
    pub(crate) fn join_weights(&self, new: &[u8], joined: Option<u64>, segments: Option<u64>, parallel: bool) -> (u128, u128) {
        // Research (`NDT_NOJOIN=1`): the segments wherever a joined stream is weighed.
        #[cfg(ndelta_knobs)]
        if crate::tune::get("NOJOIN", 0) == 1 {
            return (1, 0);
        }
        let cfg = self.config_for(new);
        let (Some(joined), Some(segments)) = (joined, segments) else {
            return (1, 1);
        };
        if !cfg.price_joins || cfg.slowdown_price == 0 {
            return (1, 1);
        }
        let start = (start_cost() + BASE_COST * self.base.len() as u64) / COST_SCALE;
        let segments = if parallel { segments.min(joined) } else { segments };
        // The decoding around the delta (a layer's) counts in both, for the cap and the price.
        let (joined, segments) = (joined + start + cfg.outer(), segments + start + cfg.outer());
        let price = cfg.slowdown_price as u64;
        let fastest = joined.min(segments);
        // Neither may decode more slowly than the cap allows.
        if !capped_at(5, cfg.slowdown_cap, true, joined, fastest) {
            return (1, 0);
        }
        if !capped_at(6, cfg.slowdown_cap, true, segments, fastest) {
            return (0, 1);
        }
        #[cfg(ndelta_knobs)]
        if crate::tune::get("JOINPRINT", 0) == 1 {
            std::eprintln!("NDTJOIN {} {} joined {joined} segments {segments}", core::panic::Location::caller().line(), new.len());
        }
        (u128::from((price - 1) * fastest + joined), u128::from((price - 1) * fastest + segments))
    }

    /// The windows of `new` starting at `starts`, parsed in parallel, each also copying from
    /// the new data before it, coded as one stream (None if the encode was abandoned), and its
    /// modelled decoding time where the level prices joining. A window with a parse in `kept`
    /// takes that one (a parse of the first window on its own is the same).
    pub(crate) fn prefixed_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
        kept: &[Option<(&Ops, Config)>],
    ) -> Option<Coding> {
        let (ops, cfg) = self.prefixed_ops(new, starts, cursors, threads, kept)?;
        let (coding, timed) = self.code_ops_priced(new, &ops, 0, cfg, None, (false, cfg.price_joins), threads);
        Some((coding, timed.map(|t| t.time)))
    }

    /// Level 0's [`Shared::prefixed_windows`]: their operations from cursor 0, for writing raw.
    pub(crate) fn prefixed_raw_ops(&self, new: &[u8], starts: &[usize], cursors: &[usize], threads: usize) -> Option<Ops> {
        self.prefixed_ops(new, starts, cursors, threads, &[]).map(|(ops, _)| plain_ops(ops))
    }

    /// The parses of [`Shared::prefixed_windows`] as one stream's operations from cursor 0, and
    /// the settings to code them with.
    fn prefixed_ops(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
        kept: &[Option<(&Ops, Config)>],
    ) -> Option<(Ops, Config)> {
        let end = |k: usize| starts.get(k + 1).copied().unwrap_or(new.len());
        let parsed = crate::parallel(starts.len(), threads, |k| match kept.get(k).copied().flatten() {
            Some((ops, cfg)) => (ops.clone(), cfg),
            None => self.parse_after(&new[..end(k)], starts[k], cursors[k]),
        });
        if self.abandoned() {
            return None;
        }
        let windows: Vec<_> = parsed.iter().zip(cursors).map(|((ops, _), &cursor)| (&ops[..], cursor)).collect();
        let mut cfg = self.config_for(new);
        cfg.approx_parse = parsed.iter().any(|p| p.1.approx_parse);
        cfg.approx_copies = parsed.iter().any(|p| p.1.approx_copies);
        // The windows' op lists are dropped on return, before the joined ones are coded.
        Some((joined_ops(&windows, 0), cfg))
    }

    /// [`Shared::encode_windows`] with each window parsed on its own, and the first window's
    /// parse where the level may parse the windows again, each after the data before it.
    fn encode_separate_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
    ) -> (Windows, Option<(Ops, Config)>) {
        let window = |k: usize| &new[starts[k]..starts.get(k + 1).copied().unwrap_or(new.len())];
        let parsed = crate::parallel(starts.len(), threads, |k| {
            self.parse(window(k), starts[k], cursors[k])
        });
        if self.abandoned() {
            let windows = Windows {
                joined: (Vec::new(), Layout::Fast),
                segments: Vec::new(),
                times: (None, None),
            };
            return (windows, None);
        }
        // Taken by the joined coding: one op list of all the new data less at the peak, while
        // the windows are coded too.
        let windows: Vec<_> = parsed.iter().zip(cursors).map(|((ops, _, _), &cursor)| (&ops[..], cursor)).collect();
        let joined: crate::sync::Lock<Option<Ops>> = crate::sync::Lock::new(Some(joined_ops(&windows, 0)));
        drop(windows);
        // Approximate copies in any window can only be coded as such.
        let mut joined_cfg = self.config_for(new);
        joined_cfg.approx_parse = parsed.iter().any(|p| p.1.approx_parse);
        joined_cfg.approx_copies = parsed.iter().any(|p| p.1.approx_copies);
        let parsed: Vec<_> = parsed
            .into_iter()
            .map(|p| crate::sync::Lock::new(Some(p)))
            .collect();
        let first = crate::sync::Lock::new(None);
        // The joined coding takes longest, so it goes first (on one thread: the segments' codings
        // take the others).
        let codings = crate::parallel(starts.len() + 1, threads, |k| {
            if k == 0 {
                let ops = joined.lock().take().unwrap_or_default();
                return self.code_ops_priced(new, &ops, 0, joined_cfg, None, (false, joined_cfg.price_joins), 1);
            }
            let taken = parsed[k - 1]
                .lock()
                .take();
            let (ops, cfg, inline) =
                taken.unwrap_or_else(|| self.parse(window(k - 1), starts[k - 1], cursors[k - 1]));
            let coded = self.code_ops_timed(window(k - 1), &ops, cursors[k - 1], cfg, inline, true);
            if k == 1 && self.text_window_prefix() {
                *first.lock() = Some((ops, cfg));
            }
            coded
        });
        #[allow(clippy::disallowed_methods)] // encoder: one a segment coded (`new / segment`), held
        let (mut codings, mut timed): (Vec<_>, Vec<_>) = codings.into_iter().unzip();
        let mut segments = codings.split_off(1);
        let joined = codings.remove(0);
        let joined_time = timed.remove(0).map(|t| t.time);
        let mut segments_time = None;
        if joined_cfg.slowdown_price > 0 {
            let price = (joined_cfg.slowdown_price, joined_cfg.slowdown_cap, joined_cfg.outer());
            segments_time = price_segments(&mut segments, timed, price, self.base.len());
        }
        let windows = Windows {
            joined,
            segments,
            times: (joined_time, segments_time),
        };
        (windows, first.lock().take())
    }

    /// Parses the segments of `new` (every `segment` bytes, each from its cursor in `cursors`)
    /// in parallel.
    pub(crate) fn parse_segments(&self, new: &[u8], segment: usize, cursors: &[usize], threads: usize) -> Vec<Parsed> {
        crate::parallel(cursors.len(), threads, |k| {
            let window = &new[k * segment..((k + 1) * segment).min(new.len())];
            let (ops, cfg, inline) = self.parse(window, k * segment, cursors[k]);
            (ops, cfg, crate::sync::Lock::new(inline))
        })
    }

    /// Codes the segments of `new` (every `segment` bytes) from their parses `parsed` in
    /// parallel. If their codings are small on average, consecutive segments are joined into
    /// groups of `1 << shift` and coded again from the same parse; returns the codings, the
    /// shift and the cursor each coding starts from.
    #[allow(clippy::disallowed_methods)] // encoder: one a segment or a group of them coded (`count`, `groups`), held
    pub(crate) fn encode_segments(
        &self,
        new: &[u8],
        segment: usize,
        cursors: &[usize],
        threads: usize,
        parsed: &[Parsed],
    ) -> Segments {
        let count = cursors.len();
        let window =
            |k: usize, g: usize| &new[k * g * segment..((k + 1) * g * segment).min(new.len())];
        if self.abandoned() {
            let empty = cursors.iter().map(|&c| (Vec::new(), Layout::Fast, c, 1)).collect();
            return (empty, 0, None);
        }
        let (segments, timed): (Vec<_>, Vec<_>) = crate::parallel(count, threads, |k| {
            let (ops, cfg, inline) = &parsed[k];
            let inline = inline
                .lock()
                .take();
            self.code_ops_timed(window(k, 1), ops, cursors[k], *cfg, inline, true)
        })
        .into_iter()
        .unzip();
        let cfg = self.config_for(new);
        let price = (cfg.slowdown_price, cfg.slowdown_cap, cfg.outer());
        let priced = |mut parts: Vec<Part>, timed: Vec<Option<Timed>>, shift: u32| -> Segments {
            if price.0 == 0 {
                return (parts, shift, None);
            }
            let mut codings: Vec<_> = parts.iter_mut().map(|p| (core::mem::take(&mut p.0), p.1)).collect();
            let time = price_segments(&mut codings, timed, price, self.base.len());
            for (part, (body, layout)) in parts.iter_mut().zip(codings) {
                (part.0, part.1) = (body, layout);
            }
            (parts, shift, time)
        };
        let total: usize = segments.iter().map(|s| s.0.len()).sum();
        let small = total < JOIN_SEGMENTS_BELOW * count;
        let big = (count / crate::tune::get("JOINGROUPS", JOIN_GROUPS)).max(1).ilog2();
        let alone = |segments: Vec<(Vec<u8>, Layout)>| -> Vec<Part> {
            segments
                .into_iter()
                .zip(cursors)
                .map(|((body, layout), &cursor)| (body, layout, cursor, 1))
                .collect()
        };
        if count < 2 || (!small && big == 0) {
            return priced(alone(segments), timed, 0);
        }
        let shift = if small {
            let per = (total / count).max(1);
            JOIN_SEGMENTS_TARGET.div_ceil(per).next_power_of_two().ilog2().max(big)
        } else {
            big
        }
        .min(count.next_power_of_two().ilog2());
        // 32-bit targets: no group longer than its tables hold (`crate::stream_held`).
        let shift = if crate::stream_held(new.len()) { shift } else { shift.min(crate::HELD_SEGMENT_LOG.saturating_sub(segment.ilog2())) };
        let g = 1usize << shift;
        let groups = count.div_ceil(g);
        let (joined, joined_timed): (Vec<_>, Vec<_>) = crate::parallel(groups, threads, |k| {
            let range = k * g..((k + 1) * g).min(count);
            let windows: Vec<_> = range.clone().map(|j| (&parsed[j].0[..], cursors[j])).collect();
            let mut cfg = self.config_for(window(k, g));
            cfg.approx_parse = range.clone().any(|j| parsed[j].1.approx_parse);
            cfg.approx_copies = range.clone().any(|j| parsed[j].1.approx_copies);
            let cursor = cursors[range.start];
            let ops = joined_ops(&windows, cursor);
            self.code_ops_timed(window(k, g), &ops, cursor, cfg, None, true)
        })
        .into_iter()
        .unzip();
        if small {
            // Small deltas: all segments joined alike, the table's segment size larger.
            let joined_total: usize = joined.iter().map(|s| s.0.len()).sum();
            return if joined_total < total {
                let parts = joined
                    .into_iter()
                    .enumerate()
                    .map(|(k, (body, layout))| (body, layout, cursors[k * g], 1))
                    .collect();
                priced(parts, joined_timed, shift)
            } else {
                priced(alone(segments), timed, 0)
            };
        }
        // Large deltas: each group of segments coded as one stream where that is smaller.
        #[allow(clippy::disallowed_methods)] // one a segment
        let (mut parts, mut parts_timed) = (Vec::with_capacity(count), Vec::with_capacity(count));
        let mut segments = segments.into_iter().zip(timed);
        for (k, ((body, layout), group_timed)) in joined.into_iter().zip(joined_timed).enumerate() {
            let range = k * g..((k + 1) * g).min(count);
            let alone: Vec<_> = segments.by_ref().take(range.len()).collect();
            let apart: usize = alone.iter().map(|s| s.0.0.len() + JOINED_ENTRY).sum();
            if range.len() > 1 && body.len() + JOINED_ENTRY < apart {
                #[allow(clippy::disallowed_methods)] // within the room for `count`: one a segment
                parts.push((body, layout, cursors[range.start], range.len()));
                #[allow(clippy::disallowed_methods)] // within the room for `count`: one a segment
                parts_timed.push(group_timed);
            } else {
                for (((body, layout), t), &cursor) in alone.into_iter().zip(&cursors[range]) {
                    #[allow(clippy::disallowed_methods)] // within the room for `count`: one a segment
                    parts.push((body, layout, cursor, 1));
                    #[allow(clippy::disallowed_methods)] // within the room for `count`: one a segment
                    parts_timed.push(t);
                }
            }
        }
        priced(parts, parts_timed, 0)
    }

    /// The smallest coding of `ops` for `new`; `inline` is their inline coding if already made
    /// (by the parser, whose model mixes binary literals if `cfg` lets it for `new`). Binary
    /// data at the levels that allow the mixed literal model is coded both with and without
    /// it.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    fn code_ops(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        try_approximate: bool,
    ) -> (Vec<u8>, Layout) {
        self.code_ops_timed(new, ops, cursor, cfg, inline, try_approximate).0
    }

    /// [`Shared::code_ops`] and, for a segment of the delta, what [`price_segments`] needs. A
    /// coding of all of the new data uses the encode's threads.
    fn code_ops_timed(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        try_approximate: bool,
    ) -> Coded {
        let priced = try_approximate && cfg.slowdown_price > 0 && new.len() != self.new_len;
        let threads = if new.len() == self.new_len { self.threads } else { 1 };
        self.code_ops_priced(new, ops, cursor, cfg, inline, (try_approximate, priced), threads)
    }

    /// [`Shared::code_ops`] and, if `priced`, the coding's [`Timed`]; the fast layout's on up
    /// to `threads` threads.
    #[allow(clippy::too_many_arguments)]
    fn code_ops_priced(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, priced): (bool, bool),
        threads: usize,
    ) -> Coded {
        let models = self.inline_models(cfg, new);
        let (coding, timed) = if models.mixed {
            self.code_ops_mixed(new, ops, cursor, cfg, inline, (try_approximate, threads), models)
        } else {
            self.code_ops_with(new, ops, cursor, cfg, inline, (try_approximate, threads), models)
        };
        if !priced {
            return (coding, None);
        }
        let timed = timed.unwrap_or_else(|| Timed {
            time: Work::coded(ops, (self.base, new), &coding, models).segment_cost(coding.0.len()),
            without: None,
        });
        (coding, Some(timed))
    }

    /// [`Shared::code_ops_with`] for the mixed literal model `models`: binary data is coded
    /// also without it.
    #[allow(clippy::too_many_arguments)]
    fn code_ops_mixed(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, threads): (bool, usize),
        models: InlineModels,
    ) -> Coded {
        // A parse priced with the mixed model codes smaller with it (L5: same sizes, 3–5% less
        // encode time without the race). Text is also coded without it: mixing decodes more
        // slowly, and keeps only where smaller and within the level's cap. Binary data parsed
        // for the mixed models (much of it new, [`Shared::parses_mixed`]) is not: its mixed
        // coding, at level 6 with context mixing, is taken as coded, neither capped nor weighed
        // against the plain one, whatever its decoding time (level 6 is the smallest level, user
        // decision D9 2026-11-19; weighing it costs 15-29% more encode, LOG 2026-11-19 L6-PRICE).
        let textual = self.looks_textual(new);
        if self.parses_mixed(cfg, new) && !textual {
            return self.code_ops_with(new, ops, cursor, cfg, inline, (try_approximate, threads), models);
        }
        let unmixed = InlineModels {
            mixed: false,
            order2: false,
            cm: false,
            ..models
        };
        let (for_mixed, for_plain) = if self.parses_mixed(cfg, new) {
            (inline, None)
        } else {
            (None, inline)
        };
        // The fast trial ([`Config::fast_trial`]) only on the coding without the mixed models:
        // level 4's coding of this parse, which a level's candidates then hold.
        let first = self.code_ops_with(new, ops, cursor, Config { fast_trial: false, ..cfg }, for_mixed, (try_approximate, threads), models);
        let plain = self.code_ops_with(new, ops, cursor, cfg, for_plain, (try_approximate, threads), unmixed);
        if plain.0.0.len() <= first.0.0.len() || crate::tune::get("NOMIX", 0) == 1 {
            return plain;
        }
        // Where the level caps decoding time, a mixed coding only within the cap of the
        // fastest candidate: the plain coding or either one without its approximate copies (a
        // segment: its own time, as `approximate` caps it).
        let whole = new.len() == self.new_len;
        let start = if whole { (start_cost() + BASE_COST * self.base.len() as u64) / COST_SCALE } else { 0 };
        let without = |t: &Timed| t.without.as_ref().map_or(t.time, |w| w.1.min(t.time));
        let fastest = match (&first.1, &plain.1) {
            (Some(timed), Some(plain_timed)) => Some(without(timed).min(without(plain_timed)) + start),
            _ => None,
        };
        let pays = |coded: &Coded| match (&coded.1, &plain.1, fastest) {
            (Some(timed), Some(plain_timed), Some(fastest)) => {
                let (time, plain_time) = (timed.time + start, plain_timed.time + start);
                let sizes = (coded.0.0.len(), plain.0.0.len());
                let outer = cfg.outer();
                let pays = !(cfg.mixed_priced && whole) || pays_for_time(cfg.slowdown_price, (sizes.0, time + outer), (sizes.1, plain_time + outer));
                cfg.capped(9, pays, time, fastest)
            }
            _ => true,
        };
        if pays(&first) {
            self.keep_alternative(new, cursor, plain);
            return first;
        }
        // A body coded for a higher level ([`Config::fallback`]) sets the mixed codings this
        // level's cap refused aside for the level chain, which weighs them within the higher
        // level's cap: level 6's level 5 body, where the fast trial made the plain coding faster
        // and level 5's cap then refused the mixed coding level 6's admits (tuning text at level 6:
        // 117 of 300 source pairs smaller, none larger; level 1-5 bodies are never fallbacks).
        let refused = cfg.fallback.then_some(first);
        // Context mixing decodes several times as slowly as the mixed models alone: where the
        // cap refuses it, the mixed coding without it (level 5's) is the next candidate.
        if models.cm {
            let mixed = self.code_ops_with(new, ops, cursor, cfg, None, (try_approximate, threads), InlineModels { cm: false, ..models });
            if mixed.0.0.len() < plain.0.0.len() && pays(&mixed) {
                self.keep_alternative(new, cursor, plain);
                if let Some(refused) = refused.filter(|r| r.0.0.len() < mixed.0.0.len()) {
                    self.keep_alternative(new, cursor, refused);
                }
                return mixed;
            }
            if cfg.fallback && mixed.0.0.len() < plain.0.0.len() {
                self.keep_alternative(new, cursor, mixed);
            }
        }
        if let Some(refused) = refused.filter(|r| r.0.0.len() < plain.0.0.len()) {
            self.keep_alternative(new, cursor, refused);
        }
        plain
    }

    /// Sets `coded` aside ([`Shared::alternatives`]) where it codes the whole new data and its
    /// decoding time is modelled: the coding the mixed one was kept over, which is smaller within
    /// the cap of a faster body of the level chain where that refuses the mixed one (level 5
    /// above level 4: the same parse, which level 4 codes so).
    fn keep_alternative(&self, new: &[u8], cursor: usize, coded: Coded) {
        if let ((coding, layout), Some(timed)) = coded
            && self.keep_alternatives
            && cursor == 0
            && new.len() == self.new_len
        {
            #[allow(clippy::disallowed_methods)] // a few alternatives a body
            self.alternatives.lock().push(((coding, layout), timed.time));
        }
    }

    /// The same, with parses another body of the encode made or may reuse ([`ParseMemo`]).
    pub(crate) fn sharing_parses(mut self, memo: Option<&'a ParseMemo>) -> Self {
        self.memo = memo;
        self
    }

    /// The same, setting codings aside ([`Shared::alternatives`]): where the level chain weighs
    /// them (above the default level; below it they would only cost encode time).
    /// The same at levels 4 and 5 ([`Shared::stretch_high`]).
    pub(crate) fn stretching_high(mut self, on: bool) -> Self {
        self.stretch_high = on;
        self
    }

    pub(crate) fn keeping_alternatives(mut self) -> Self {
        self.keep_alternatives = true;
        self
    }

    /// The level 0 coding [`Shared::encode_whole`] set aside, if any (a whole delta).
    pub(crate) fn take_raw_alternative(&self) -> Option<Vec<u8>> {
        self.raw_alternative.lock().take()
    }

    /// The codings [`Shared::keep_alternative`] and [`Shared::encode_whole`] set aside.
    pub(crate) fn take_alternatives(&self) -> Vec<SetAside> {
        core::mem::take(&mut *self.alternatives.lock())
    }

    /// [`Shared::code_ops`] with the inline models `models`, the fast layout's on up to
    /// `threads` threads.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn code_ops_with(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, threads): (bool, usize),
        models: InlineModels,
    ) -> Coded {
        let base = self.base;
        // Whether this coding is the whole delta (its times from the start), not a segment.
        let whole = new.len() == self.new_len;
        // Dictionary words are in the inline coding (where enough to pay for its models' 2 bytes)
        // and the fast layout; the others take them as literals. A coding without words is as it
        // was before there was a dictionary, so the parser's coding with one is not it.
        let (word_ops, plain) = (ops, without_words(ops));
        let ops = plain.as_deref().unwrap_or(ops);
        let soft = models.soft && crate::codec::soft_distances(word_ops, cursor, !models.exact_targets) >= FEW_SOFT;
        let models = InlineModels { soft, ..models };
        let with_words = InlineModels { words: models.words && word_count(word_ops) >= FEW_WORDS, ..models };
        let coder_models = self.parse_models(cfg, new);
        let inline = inline.filter(|_| (with_words.words || !coder_models.words) && soft == coder_models.soft);
        let models = InlineModels { words: false, ..models };
        // What the cap leaves out of a segment's modelled time: the start, which is the delta's.
        let start = if new.len() == self.new_len { 0 } else { (start_cost() + BASE_COST * base.len() as u64) / COST_SCALE };
        let outer = u64::try_from(u128::from(cfg.outer()) * new.len() as u128 / self.new_len.max(1) as u128).unwrap_or(u64::MAX);
        // `best`'s decoding work is that of `ops` in its layout unless given; decode time
        // weighs here only where this coding is the whole delta (a segment's own size and time
        // are not the delta's: `price_segments` weighs it for the delta).
        let approximate = |best: (Vec<u8>, Layout), work: Option<Work>, faster, quick| -> Chosen {
            let work = work.unwrap_or_else(|| Work::coded(ops, (base, new), &best, models));
            if !try_approximate {
                return (best, work, None);
            }
            let price = if new.len() == self.new_len { cfg.slowdown_price } else { 0 };
            approximate(
                base,
                new,
                ops,
                cursor,
                (best, work, Price { rate: price, faster, cap: capped_from(cfg, start), outer, fastest: None }),
                (quick, cfg.approx_search, cfg.approx_priced, self.known_textual(new)),
                (models, &self.over_cap),
            )
        };
        // An inline coding with other models is a separated layout of inline mode.
        let layout_of = |models: InlineModels| if models.plain() { Layout::Inline } else { Layout::Separated };
        let inline = || {
            let (ops, models) = if with_words.words { (word_ops, with_words) } else { (ops, models) };
            (inline.unwrap_or_else(|| encode_inline(base, new, ops, cursor, models)), layout_of(models))
        };
        let inline_layout = layout_of(models);
        let literals: usize = ops.iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
        // Level 2 codes binary data in the fast layout's approximate form, as level 1 does,
        // for decoding speed.
        // Also text-like stretches of binaries that the parse took approximately: in the
        // separated layout a joined group of caddy's (2 MB) decoded in 10% of all its time.
        if cfg.fast_slack == FAST_ALWAYS && (!self.looks_textual(new) || cfg.approx_parse) {
            return (scan_coding(base, new, ops, cursor, false, true), None);
        }
        // Research (`NDT_NOAPX=1`): no approximate copies anywhere, also here.
        if cfg.approx_parse && (literals * 2 >= new.len() || crate::tune::get("NOAPX", 0) == 1) {
            // Mostly literals (compressed data): approximate copies can only save on the copied
            // bytes, and the approximate coding codes literals and copy flags at a higher cost.
            // The runs become exact copies and literals, coded as exact parses are (zstd
            // packages at level 3: 152 of 152 segments 2.3-2.9% smaller so; 30 pairs -0.85%,
            // decoded 5x faster). Executables' segments are 0.1-23% literals.
            let exact = canonical_owned(exact_runs(base, new, &absolute_ops(ops, cursor)), cursor);
            let exact_cfg = Config { approx_parse: false, ..cfg };
            return self.code_ops_with(new, &exact, cursor, exact_cfg, None, (try_approximate, threads), models);
        }
        if cfg.approx_parse {
            // Approximate copies are all it can be coded as: as parsed, and chained along
            // their diagonals.
            let absolute = absolute_ops(ops, cursor);
            let mode = inline_flags(base, new, &absolute);
            // Without a size limit, never `None`.
            let plain = encode_approximate(base, new, ops, cursor, mode, (usize::MAX, None), models);
            let limit = plain.as_ref().map_or(0, |a| a.coded.len());
            let merged =
                merge_diagonals(base, new, &absolute, true, 1, MERGE_RECENT, MERGE_SIMILAR)
                    .and_then(|chained| machine_copies(base, new, &chained, cursor, limit, models));
            return merged.or(plain).map_or(((Vec::new(), Layout::Separated), None), |a| {
                let time = a.work.segment_cost(a.coded.len());
                ((a.coded, Layout::Separated), Some(Timed { time, without: None }))
            });
        }
        if cfg.scan || cfg.approx_copies {
            // Not the stream joined from text windows, which one thread codes and decodes.
            let scanned = scan_coding(base, new, ops, cursor, cfg.race && cfg.scan, false);
            // Compressed data keeps a few percent of structure that the mixed literal model
            // finds and the scan's order-0 literals do not (a PNG of level 9 deflate output
            // at level 5: stored 92,561, so coded 90,358; parsed optimally 87,998).
            if cfg.mixes_literals() && models.mixed && !cfg.approx_copies {
                let coded = encode_inline(base, new, ops, cursor, models);
                if coded.len() < scanned.0.len() {
                    return ((coded, inline_layout), None);
                }
            }
            return (scanned, None);
        }
        if cfg.fast_slack == FAST_ALWAYS && self.looks_textual(new) {
            return ((crate::fast::encode_smaller(base, new, word_ops, cursor, !cfg.greedy, threads).0, Layout::Fast), None);
        }
        if cfg.fast {
            // Static tables fit text; other data keeps the adaptive coder unless the fast
            // layout is nearly as small.
            // Clustered literal contexts from level 2: at level 1 their encoding time (+7%)
            // costs 1:1 updates more than their size (-0.9%) saves.
            let (fast, tables) = crate::fast::encode_smaller(base, new, word_ops, cursor, !cfg.greedy, threads);
            let fast_work = Work { tables, ..Work::of(ops, base.len(), new.len()).with_layout(CostLayout::Fast) };
            // The fastest level codes text in the fast layout only: the adaptive one was never
            // the quarter smaller it would have to be (2,330 tuning pairs of fair12-14 and 8
            // container pairs: the same deltas without trying it, 3-6% less encode time).
            // Separated codings (difference literals, approximate copies) must be 1/16 smaller
            // and pay for decoding more slowly ([`FAST_SLOWDOWN_PRICE`]), or (difference
            // literals) be smaller and decode 1/16 faster.
            if cfg.greedy {
                let faster = Some((fast.len(), fast_work.cost(fast.len())));
                return timed(approximate((fast, Layout::Fast), Some(fast_work), faster, true));
            }
            // Against the adaptive codings the other levels compare: the parser's inline one is
            // there already (a separated one alone came out 9% larger on a 3.5 MB script).
            let adaptive =
                inline_or_separated(base, new, ops, literals, cursor, inline());
            // Approximate copies must also pay for decoding more slowly than the fast layout.
            let faster = Some((fast.len(), fast_work.cost(fast.len())));
            let (adaptive, adaptive_work, passed) = approximate(adaptive, None, faster, cfg.greedy);
            let fast_len = fast.len();
            let wins = |other: usize| forced(3, fast_len <= other + other / 100 * usize::from(cfg.fast_slack) + FAST_SLACK_BYTES);
            if wins(adaptive.0.len()) {
                let time = fast_work.segment_cost(fast_len);
                return ((fast, Layout::Fast), Some(Timed { time, without: None }));
            }
            // Research (`NDT_CAPLAYOUT=1`): the adaptive layout too only within the cap of the
            // fast one ([`SLOWDOWN_CAP`]).
            if crate::tune::get("CAPLAYOUT", 0) == 1
                && let Some((cap, start)) = capped_from(cfg, start)
                && !capped_at(3, cap, true, adaptive_work.cost(adaptive.0.len()) - start, fast_work.cost(fast_len) - start)
            {
                let time = fast_work.segment_cost(fast_len);
                return ((fast, Layout::Fast), Some(Timed { time, without: None }));
            }
            // Beyond the slack, the adaptive layout also pays the level's price for its modelled
            // decoding time over the fast one's, as the level's other choices do
            // ([`pays_for_time`]): a whole delta on its times from the start, a segment on its own
            // (offered to `price_segments` as a segment's alternative, the fast coding changed which
            // other segments kept approximate copies within the delta's cap: 4 of 29 DEX pairs
            // changed, two decoded 2.7-3.8% more slowly). The slack stays a floor, so the price only
            // ever moves codings to the faster layout (alone it would take the adaptive one for
            // less than 3% where the start makes the times nearly equal). Size alone 3% beyond
            // the slack took the adaptive layout at up to 4.7x the decode instructions (a 22 MB JSON
            // 0->4 3.7% smaller); with the price 277 of 8,572 tuning pairs (fair12-14 text,
            // sample, chains, containers, executables, DEX) go fast: per-file median 1.0000 in every
            // category, those 6.1% larger (text totals +2.2..+3.6%), decoded in 0.65x the cycles
            // (none slower). Not in a lower level's body for a higher level, which keeps the
            // smallest (where the price would have refused it there, the body is not the one its
            // level keeps: [`Shared::unpriced`]). Research: `NDT_LAYOUTPRICE=0` (size alone).
            if crate::tune::get("LAYOUTPRICE", 1) == 1 && cfg.slowdown_price > 0 {
                let time = |len: usize, work: &Work| (if whole { work.cost(len) } else { work.segment_cost(len) }) + outer;
                let fast_time = time(fast_len, &fast_work);
                let pays = |len: usize, work: &Work| pays_for_time(cfg.slowdown_price, (len, time(len, work)), (fast_len, fast_time));
                if cfg.fallback {
                    if !pays(adaptive.0.len(), &adaptive_work) {
                        self.unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                } else if !pays(adaptive.0.len(), &adaptive_work) {
                    // Without approximate copies, the adaptive coding may still pay.
                    let (coding, work) = passed
                        .filter(|(other, work)| !wins(other.0.len()) && pays(other.0.len(), work))
                        .unwrap_or(((fast, Layout::Fast), fast_work));
                    return timed((coding, work, None));
                }
            }
            // Without approximate copies, the fast layout may have won.
            let passed = passed.map(|(other, work)| if wins(other.0.len()) { ((fast, Layout::Fast), fast_work) } else { (other, work) });
            return timed((adaptive, adaptive_work, passed));
        }
        if cfg.greedy && literals >= SEPARATE_ONLY_LITERALS {
            return (
                (encode_separated(base, new, ops, literals, cursor), Layout::Separated),
                None,
            );
        }
        let (inline, inline_layout) = inline();
        let separated = (literals >= SEPARATE_MIN_LITERALS).then(|| encode_separated(base, new, ops, literals, cursor));
        let best = match separated {
            Some(separated) if separated.len() <= inline.len() + inline.len() / 100 * usize::from(cfg.separate_slack) => (separated, Layout::Separated),
            _ => (inline, inline_layout),
        };
        let chosen = approximate(best, None, None, false);
        if cfg.fast_trial && chosen.0.0.len() <= FAST_TRIAL_MAX && self.looks_textual(new) {
            return fast_if_smaller((base, new), ops, word_ops, cursor, chosen);
        }
        timed(chosen)
    }
}
