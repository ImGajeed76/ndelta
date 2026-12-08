//! Choosing among codings by size and decoding time: approximate copies tried, the decode work
//! model ([`Work`]), prices and the caps on slowdown.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// `best`, or a smaller separated layout with difference literals or approximate copies: the
/// coding, its decoding work, and the coding approximate copies were taken over, if they were.
/// `textual` is [`looks_textual`] for `new` if known; `priced`: [`Config::approx_priced`].
#[allow(clippy::too_many_lines)]
pub(super) fn approximate(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    (mut best, mut best_work, price): ((Vec<u8>, Layout), Work, Price),
    (quick, search, priced, textual): (bool, bool, bool, Option<bool>),
    (models, over_cap): (InlineModels, &core::sync::atomic::AtomicBool),
) -> Chosen {
    if (quick && ops.len() < QUICK_MIN_OPS) || crate::tune::get("NOAPX", 0) == 1 {
        return (best, best_work, None);
    }
    // Clusters pay off on archives of text, merged across their headers; the look-ahead and
    // plain modes on machine code. The first candidate is from the family that fits the data;
    // besides the look-ahead variant of it, only that family is tried. In text, a stretch is bridged only where nearly all of it matches:
    // half-matching text is an edit, not a moved field.
    let records_family = textual.unwrap_or_else(|| looks_textual(new));
    let similar = if records_family {
        TEXT_MERGE_SIMILAR
    } else {
        MERGE_SIMILAR
    };
    let absolute = absolute_ops(ops, cursor);
    let Some(chained) =
        merge_diagonals(base, new, &absolute, true, MIN_JOINS, MERGE_RECENT, similar)
    else {
        return (best, best_work, None);
    };
    // In recompiled code a good share of the operations line up along diagonals; in text
    // few do, and approximate copies would only cost time.
    let needed = if quick {
        QUICK_CHAINED_SHARE
    } else {
        CHAINED_SHARE
    };
    if (absolute.len() - chained.len()) * needed < absolute.len() {
        return (best, best_work, None);
    }
    // Approximate copies decode bytewise, so they must save clearly; at the fastest level,
    // where decode speed matters most, twice as clearly.
    let margin = if quick { QUICK_APPROXIMATE_MARGIN } else { APPROXIMATE_MARGIN };
    let fastest = price.faster.map_or(u64::MAX, |f| f.1).min(best_work.cost(best.0.len()));
    let price = Price { fastest: priced.then_some(fastest), ..price };
    // At the fastest level difference literals too must save as clearly and pay for their time,
    // or decode clearly faster; where `priced`, pay for their time. Segments can return to what
    // they replace ([`price_segments`]).
    let mut replaced = None;
    if let Some((separated, work)) = difference_literals(base, new, &absolute, cursor, similar, !records_family)
        && forced(
            1,
            separated.len() < best.0.len()
                && if quick {
                    clearly_pays_or_faster((separated.len(), &work), (best.0.len(), &best_work), price, margin)
                } else if priced {
                    clearly_pays((separated.len(), &work), (best.0.len(), &best_work), price, usize::MAX)
                } else {
                    price.capped(2, work.cost(separated.len()), best_work.cost(best.0.len()))
                },
        )
    {
        let before = (core::mem::replace(&mut best, (separated, Layout::Separated)), core::mem::replace(&mut best_work, work));
        replaced = quick.then_some(before);
    }
    // The other variants are tried only when the first comes close (at the fastest level,
    // only when it is as small as it must be); else each only as large as it may be.
    let first = canonical_ops(&chained, cursor);
    // Where `clearly_pays` alone takes or refuses the candidate kept (not `priced`) and the coding
    // is a whole delta's, a candidate it refuses for its size and time (past the cap, or too
    // slow for what it saves) stops coding there: it would only take the place of a later one
    // that is taken. Below the fastest level one stopped counts as coming close, for the
    // variants; at the fastest only one that may be taken does.
    let stopped = core::cell::Cell::new(false);
    let plain = (best.0.len(), best_work.cost(best.0.len()));
    let refuses = |size: usize, time: u64| {
        !price.capped(1, time, plain.1)
            || [Some(plain), price.faster]
                .into_iter()
                .flatten()
                .any(|(other, other_time)| !pays_for_time(price.rate, (size, time + price.outer), (other, other_time + price.outer)))
    };
    let whole = price.cap.is_some_and(|(_, start)| start == 0);
    let stop: Option<Refusal<'_>> = (whole && !priced).then_some((&refuses, &stopped));
    let close = if crate::tune::get("FORCE", 0) == 2 {
        usize::MAX
    } else if quick || priced {
        best.0.len() - best.0.len() / margin
    } else {
        best.0.len() + best.0.len() / 10
    };
    let machine = !records_family && !quick;
    if machine && !search {
        drop(absolute);
        return clearly_smaller(
            best,
            (best_work, price),
            machine_copies(base, new, &chained, cursor, close, models),
            margin,
        );
    }
    // On machine code the inline coding usually wins: heavily changed code has many literals.
    let first_mode = if records_family {
        LiteralMode::ApproximateClusters
    } else {
        LiteralMode::InlineApproximateAhead
    };
    let mut smallest = None;
    // The candidate to code again with plain flags where the maps predict them.
    let mut source = Retry::default();
    let kept = keep_approximate(&mut smallest, encode_approximate(base, new, &first, cursor, first_mode, (close, stop), models), price);
    source.note(kept, &first, first_mode);
    // Machine code with text in it (scripts, string tables) may still be best coded as code.
    let machine = (records_family && !printable_at_least(new, PURE_TEXT_SHARE))
        .then(|| merge_diagonals(base, new, &absolute, true, MIN_JOINS, MERGE_RECENT, MERGE_SIMILAR))
        .flatten()
        .map(|machine| canonical_owned(extend_forward(base, new, &machine), cursor));
    if let Some(machine) = &machine {
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let candidate = encode_approximate(base, new, machine, cursor, LiteralMode::Approximate, (limit, stop), models);
        source.note(keep_approximate(&mut smallest, candidate, price), machine, LiteralMode::Approximate);
    }
    if smallest.is_none() && (quick || !stopped.get()) && !priced {
        return (best, best_work, replaced);
    }
    let (lists, variants) = later_variants(
        base,
        new,
        absolute,
        chained,
        cursor,
        similar,
        (quick, search),
    );
    let ops_of = |list: Option<usize>| list.map_or(&first[..], |k| &lists[k][..]);
    for (k, &(list, mode)) in variants.iter().enumerate() {
        let variant = ops_of(list);
        // Merges often find nothing more, leaving variants that were tried already.
        let tried = |&(l, m): &(Option<usize>, LiteralMode)| m == mode && ops_of(l) == variant;
        if (mode == first_mode && variant == &first[..]) || variants[..k].iter().any(tried) {
            continue;
        }
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let candidate = encode_approximate(base, new, variant, cursor, mode, (limit, stop), models);
        source.note(keep_approximate(&mut smallest, candidate, price), variant, mode);
    }
    // Where the maps predict the change flags (levels 4-6), which costs a lookup per copied
    // byte, the coding kept also with plain flags, or where the cap refused every candidate,
    // the smallest: price and cap choose (x86 executables at level 4: predicted flags 0.5%
    // smaller per file for 1.2-2.6x the decoding cycles; LOG 2026-11-07 core rounds 21-22).
    // Research: `NDT_PLAINFLAGS=1` only the kept one, `0` never.
    let plain_flags = crate::tune::get("PLAINFLAGS", 2);
    if models.predicted
        && priced
        && ((plain_flags == 1 && source.refused.is_none()) || plain_flags == 2)
        && let Some(mode) = source.mode
        && mode != LiteralMode::ApproximateClusters
    {
        let ops = source.ops;
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let plain = InlineModels { predicted: false, ..models };
        keep_approximate(&mut smallest, encode_approximate(base, new, ops, cursor, mode, (limit, None), plain), price);
    }
    let (coding, work, passed) = clearly_smaller(best, (best_work, price), smallest, margin);
    // The cap kept the level from a smaller candidate: its body may be weighed against the
    // level below's ([`Shared::over_cap`]).
    if source.least_refused.is_some_and(|r| r < coding.0.len()) {
        over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(ndelta_knobs)]
    if crate::tune::get("APXPRINT", 0) == 1 {
        std::eprintln!("NDTAPX {} {} {} {} {}", new.len(), coding.0.len(), work.cost(coding.0.len()), fastest, passed.is_some());
    }
    (coding, work, replaced.or(passed))
}

/// Keeps `candidate` in `kept` where its size, weighed by its decoding time as `price` weighs
/// it, is at most `kept`'s, and its time is within `price`'s cap: whether it was kept, and its
/// size where the cap refused it.
fn keep_approximate(kept: &mut Option<Approximate>, candidate: Option<Approximate>, price: Price) -> Keeping {
    let Some(c) = candidate else { return Keeping::Left };
    let time = c.work.cost(c.coded.len());
    // A segment's are capped for the delta, as in `clearly_pays`.
    let whole = price.cap.is_some_and(|(_, start)| start == 0);
    if whole && price.fastest.is_some_and(|fastest| !price.capped(1, time, fastest)) {
        return Keeping::Refused(c.coded.len());
    }
    if kept.as_ref().is_none_or(|k| price.weighed(c.coded.len(), time) <= price.weighed(k.coded.len(), k.work.cost(k.coded.len()))) {
        *kept = Some(c);
        return Keeping::Kept;
    }
    Keeping::Left
}

/// What [`keep_approximate`] did with a candidate.
#[derive(Clone, Copy)]
enum Keeping {
    Kept,
    Left,
    /// Over the cap, this many bytes.
    Refused(usize),
}

/// The operations and mode of the approximate coding kept, or while none is, of the smallest
/// one the cap refused.
#[derive(Default)]
struct Retry<'o> {
    ops: &'o [(Option<Src>, usize)],
    /// `None` while nothing is noted.
    mode: Option<LiteralMode>,
    /// The size of the refused one, while no coding is kept.
    refused: Option<usize>,
    /// The smallest candidate the cap refused.
    least_refused: Option<usize>,
}

impl<'o> Retry<'o> {
    fn note(&mut self, kept: Keeping, ops: &'o [(Option<Src>, usize)], mode: LiteralMode) {
        let least_refused = match kept {
            Keeping::Refused(size) => Some(self.least_refused.map_or(size, |r| r.min(size))),
            _ => self.least_refused,
        };
        match kept {
            Keeping::Kept => *self = Self { ops, mode: Some(mode), refused: None, least_refused },
            Keeping::Refused(size) if self.refused.is_some_and(|r| size < r) || self.mode.is_none() => {
                *self = Self { ops, mode: Some(mode), refused: Some(size), least_refused };
            }
            _ => self.least_refused = least_refused,
        }
    }
}

/// The largest coding (at most `close` bytes) that may still replace `kept` as
/// [`keep_approximate`] weighs them: one decoding at least as fast as the fastest candidate.
fn approximate_limit(kept: Option<&Approximate>, price: Price, close: usize) -> usize {
    kept.map_or(close, |k| {
        let weighed = price.weighed(k.coded.len(), k.work.cost(k.coded.len())) / u128::from(price.unit());
        usize::try_from(weighed).unwrap_or(usize::MAX).min(close)
    })
}

/// The decoder loop a coding runs through, for [`Work::cost`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CostLayout {
    /// Adaptive range coding, literals inline (plain models).
    Inline,
    /// Inline with the mixed literal models (text).
    InlineModels,
    /// Operations range coded, literals in rANS blocks.
    Separated,
    /// Static or fitted tables.
    Fast,
    /// Approximate copies with inline literals, and with separated ones.
    InlineApprox,
    SeparatedApprox,
    /// Inline with binary contexts, without and with approximate copies: one decoder loop.
    InlineBinary,
    InlineBinaryApprox,
    /// Separated, its literals differences from the base, in binary data.
    SeparatedDiffs,
}

/// What a coding of operations costs to decode, as its encoder counts it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Work {
    pub(super) layout: CostLayout,
    pub(super) base: u64,
    pub(super) copies: u64,
    pub(super) literals: u64,
    pub(super) out: u64,
    /// Approximate copies in the cluster variant, and with flags the maps predict.
    pub(super) clusters: bool,
    pub(super) predicted: bool,
    /// Entries of the context-mixing model's tables (level 6 text, [`crate::cm`]); 0 without it.
    pub(super) cm_tables: u64,
    /// Literals in the mixed models without order-2 contexts (binary data, levels 5-6), and
    /// whether by context mixing ([`MIXED_BINARY_COSTS`]).
    pub(super) binary_mixed: (bool, bool),
    pub(super) approx: crate::approx::Work,
    /// The fast layout's tables.
    pub(super) tables: crate::fast::TableWork,
}

impl Work {
    /// The work of `ops` (for `new_len` bytes from a `base_len`-byte base) in the inline
    /// layout without approximate copies.
    pub(super) fn of(ops: &[(Option<Src>, usize)], base_len: usize, new_len: usize) -> Self {
        let (mut copies, mut literals) = (0u64, 0u64);
        for &(src, len) in ops {
            match src {
                Some(_) => copies += 1,
                None => literals += len as u64,
            }
        }
        Self {
            layout: CostLayout::Inline,
            base: base_len as u64,
            copies,
            literals,
            out: new_len as u64,
            clusters: false,
            predicted: false,
            cm_tables: 0,
            binary_mixed: (false, false),
            approx: crate::approx::Work::default(),
            tables: crate::fast::TableWork::default(),
        }
    }

    /// The modelled decoding time (beyond the start) of a splice of `coded` bytes
    /// ([`crate::splice`]): the new data around its `inserted` stored bytes copied from a
    /// `base_len`-byte base, as a separated coding of two copies and those literals.
    pub(crate) fn splice_time(base_len: usize, new_len: usize, inserted: usize, coded: usize) -> u64 {
        let copied = new_len - inserted;
        let ops = [(Some(Src::Base(0)), copied / 2), (None, inserted), (Some(Src::Base(0)), copied - copied / 2)];
        Self::of(&ops, base_len, new_len).with_layout(CostLayout::Separated).segment_cost(coded)
    }

    pub(super) fn with_layout(self, layout: CostLayout) -> Self {
        Self { layout, ..self }
    }

    /// The work of `coded`, a coding of `ops` for `new` against `base` without approximate
    /// copies.
    pub(super) fn coded(ops: &[(Option<Src>, usize)], (base, new): (&[u8], &[u8]), coded: &(Vec<u8>, Layout), models: InlineModels) -> Self {
        let layout = cost_layout(&coded.0, coded.1, models);
        // The decoder sizes the tables to the coding's output (`Cm::new`).
        #[cfg(feature = "cm")]
        let cm_tables = if models.cm && layout == CostLayout::InlineModels { 1 << crate::cm::table_bits(new.len()) } else { 0 };
        #[cfg(not(feature = "cm"))]
        let cm_tables = 0;
        Self { cm_tables, ..Self::of(ops, base.len(), new.len()).with_layout(layout) }.mixing(models)
    }

    /// The same, its literals coded as `models` code them: the mixed models without order-2
    /// contexts where its layout codes literals inline.
    pub(super) fn mixing(self, models: InlineModels) -> Self {
        let inline = matches!(
            self.layout,
            CostLayout::Inline | CostLayout::InlineApprox | CostLayout::InlineBinary | CostLayout::InlineBinaryApprox
        );
        let mixed = inline && models.mixed && !models.order2;
        Self { binary_mixed: (mixed, mixed && models.cm), ..self }
    }

    /// [`Work::cost`] but for the start of the decoding and its base: a segment's share.
    pub(super) fn segment_cost(&self, bytes: usize) -> u64 {
        self.cost(bytes)
            .saturating_sub((start_cost() + BASE_COST * self.base) / COST_SCALE)
    }

    /// Modelled decoding cycles (user space, one thread) of a `bytes`-byte coding with
    /// this work, the start of a decoding and its base included: unit costs fitted to measured
    /// decodes of tuning pairs ([`UNIT_COSTS`]).
    pub(crate) fn cost(&self, bytes: usize) -> u64 {
        let [segment, copy, literal, out, byte, seeded] = if self.layout == CostLayout::Fast && self.tables.second {
            FAST2_COSTS
        } else {
            UNIT_COSTS[self.layout as usize]
        };
        let a = self.approx;
        let approx = match (self.clusters, self.layout) {
            (true, _) => CLUSTER_COSTS,
            (false, CostLayout::InlineBinary | CostLayout::InlineBinaryApprox) if self.predicted => BINARY_PREDICTED_APPROX_COSTS,
            (false, CostLayout::InlineBinary | CostLayout::InlineBinaryApprox) => BINARY_APPROX_COSTS,
            (false, _) if self.predicted && a.x86_code => MACHINE_PREDICTED_APPROX_COSTS,
            (false, _) if self.predicted => PREDICTED_APPROX_COSTS,
            (false, _) => APPROX_COSTS,
        };
        let units = [a.inexact, a.inexact_bytes, a.changed, a.cluster_bytes, a.linked, a.searched];
        let t = self.tables;
        let tables = [t.indexed, t.built, t.fitted, t.fitted_built, t.slow];
        let dot = |costs: &[u64], units: &[u64]| -> u64 { costs.iter().zip(units).map(|(&c, &n)| c * n).sum() };
        (start_cost()
            + BASE_COST * self.base
            + segment
            + copy * self.copies
            + literal * self.literals
            + out * self.out
            + LARGE_OUT_COST * self.out.saturating_sub(LARGE_OUT)
            + crate::tune::get("KFRESH", KERNEL_FRESH_COST) as u64 * self.out
            + if self.layout == CostLayout::Fast {
                crate::tune::get("FLOUT", FAST_LARGE_OUT_COST) as u64 * self.out.saturating_sub(LARGE_OUT)
            } else {
                0
            }
            + byte * bytes as u64
            + if self.literals > 0 { seeded } else { 0 }
            + if self.literals > 0 && self.layout == CostLayout::InlineModels {
                SEED_SAMPLE_COST * self.base.min(crate::codec::O2_SAMPLE as u64)
            } else {
                0
            }
            + if self.cm_tables > 0 { CM_COSTS[0] * self.literals + CM_COSTS[1] * self.cm_tables + CM_COSTS[2] } else { 0 }
            + match self.binary_mixed {
                (true, false) => MIXED_BINARY_COSTS[0] * self.literals,
                (true, true) => MIXED_BINARY_COSTS[1] * self.literals + MIXED_BINARY_COSTS[2],
                (false, _) => 0,
            }
            + dot(&approx, &units)
            + dot(&TABLE_COSTS, &tables))
            / COST_SCALE
    }
}

/// Decoding costs in `1/COST_SCALE` cycles: starting (beyond a segment's: the process and the
/// container, measured on deltas of a few bytes) and per base byte. The start, and text's rows'
/// cost of an output byte, refitted to the decoder that writes segments in place (8,967
/// decodes of the fair12-14 and everyday tuning pairs, one thread, LOG 2026-11-06 "decode
/// model level"): predicted/measured by output size below 64 KB, 64 KB-1 MB, 1-8 MB and from
/// 8 MB 0.93/1.01/1.21/1.23 -> 0.97/1.01/1.09/0.97, mean |log| 0.131 -> 0.107; the output
/// bytes cost a quarter of before (none at all fits best, 0.107 out of fold, but left decodes
/// of 8 MB or more at 0.83).
pub(crate) const START_COST: u64 = 3_800_000;
/// [`START_COST`]; research: `NDT_START` (the start in `1/COST_SCALE` cycles, for the cap's basis:
/// a library's first decode, a CLI's).
pub(crate) fn start_cost() -> u64 {
    match crate::tune::get("START", 0) {
        0 => START_COST,
        start => start as u64,
    }
}
pub(super) const BASE_COST: u64 = 1;
/// Per layout ([`CostLayout`] order): a segment, a copy, a
/// literal byte, an output byte, a coded byte, and the literal model's seeding from the base
/// (inline layouts with literals). Approximate copies add theirs to their layout's. Text's
/// rows: fitted to one-thread decoding cycles of 10,686 deltas of tuning pairs (fair12-14,
/// everyday sets, every layout levels 1 and 3 choose between made for each pair), the start
/// measured apart (LOG 2026-11-06 "decode-time model on cycles"); before, separated codings
/// paid nothing per output byte (an 11 MB pair modelled at 0.40x the fast layout's time,
/// measured 1.02x). The rows of binary contexts (but the segment and coded byte, LOG 2026-11-05
/// "binary decode row"): refitted to one-thread decoding cycles of 805 deltas of executables,
/// fonts, images, office documents, PDFs and archives of the tuning sets, each kind weighted alike,
/// with terms for the font and container layers' own work (LOG 2026-11-07 "layers in the decode
/// model"): executables' mean |log| error 0.103 -> 0.078, fonts' 0.276 -> 0.231. The mixed models'
/// row, which levels 1-3 never use, fitted with [`CM_COSTS`] and [`SEED_SAMPLE_COST`] to 937 level
/// 5 and 6 text deltas of 300 tuning pairs, with and without context mixing, to the decoder that
/// writes in place (LOG 2026-11-06 core rounds 16 and 19): its seeding is most of a small delta's
/// time.
/// Difference literals in binary data: the separated row with the copy, literal and coded-byte
/// costs fitted, the rest of the model kept, to 59 deltas of executables (levels 1, 3 and 4),
/// fonts and images with such segments, out of fold by program: modelled 1.49x -> 1.00x their
/// cycles at level 4 on executables (median), fonts 1.45x -> 0.99x; a copy there costs 390
/// cycles, a text one 640 at the same coded size per copy, so text keeps its row (one row for
/// both left text's at 0.70x on some of level 1's; LOG 2026-11-07 core round 22).
const UNIT_COSTS: [[u64; 6]; 9] = [
    [1_818_449, 2_614, 2_458, 1, 3_212, 1_855_549],
    [0, 0, 7_646, 0, 9_803, 5_024_111],
    [2_228_067, 10_307, 84, 2, 0, 0],
    [561_578, 2_745, 386, 1, 0, 0],
    [0, 3_134, 0, 1, 6_439, 8_920_122],
    [8_497_849, 9_642, 0, 2, 253, 0],
    [0, 5_697, 2_955, 4, 1_191, 0],
    [0, 5_697, 2_955, 4, 1_191, 0],
    [2_228_067, 6_222, 31, 2, 836, 0],
];
/// [`UNIT_COSTS`] of the fast layout's second form (its tables fitted, literals in contexts of
/// their own): fitted with the other rows kept (LOG 2026-11-06 "second form's row"). The first
/// form's row had charged its literal-heavy codings up to 1.5x their measured time.
const FAST2_COSTS: [u64; 6] = [289_988, 2_934, 327, 2, 0, 0];
/// Output bytes beyond `LARGE_OUT` cost `LARGE_OUT_COST` more each, in every layout: large
/// outputs had decoded in 1.19x their modelled time (median of 54 text decodes of 8 MB or
/// more). The bound minimised the error out of fold over all decodes of 1 MB or more (from
/// 1 to 16 MiB tried); it is about this machine's last-level cache.
const LARGE_OUT: u64 = 8 << 20;
const LARGE_OUT_COST: u64 = 2;
/// The fast layout's output bytes beyond `LARGE_OUT` cost this much more (both forms): its rows,
/// fitted where outputs stay in the cache, left large outputs at 0.2-0.3x their time (one-thread
/// cycles of 30-300 MB text, tar and data decodes at level 1: 0.62-0.88 cycles a byte more,
/// 1.56 on a Go toolchain tar). The other layouts' large outputs were within 0.2 cycles a byte.
/// Research: `NDT_FLOUT` (0: as before).
const FAST_LARGE_OUT_COST: usize = 13;
/// The kernel's work per output byte, which the rows above (user space) leave out: the levels'
/// caps and prices weigh the whole decode a library user pays (coordinator's decisions
/// 2026-11-07, 2026-11-08). The output is built in fresh memory, mapped and zeroed at first touch:
/// every coding's output, as a library decode writes it all into its buffer. The CLI's own
/// writing (the copy into the page cache, its writeback, and the holes its writer leaves for
/// long copies) is not the decode's and stays out, as the process's start, exit and opens do: on
/// 8 text deltas weighed whole, library decodes' approximate/exact ratio 1.40 was modelled 1.86
/// with the holes, 1.49 without (LOG 2026-11-08 hist 26), and the writeback's cost per byte, the
/// same for every coding of a file, made slower codings look closer to the fastest (an SVG at
/// level 1 then took the separated layout, 1.7x the fast one's library decode; hist 27). Fitted
/// to the bare-metal Ryzen's profiles (Zen 5, Linux 7.2; a caddy ELF decode, 52 MB: maps 0.11
/// and page faults 0.35 cycles a byte), scaled from this VM's measured difference (a 22 MB JSON
/// at level 3: approximate copies 1.5 cycles a byte more than the fast coding whose copies
/// became holes) by the machines' ratio (the VM's kernel 3.4-5.6 cycles a byte against the
/// Ryzen's 1.2-1.6). Research: `NDT_KFRESH` (0: none).
pub(crate) const KERNEL_FRESH_COST: usize = 7;
/// Approximate copies' costs: per inexact copy, byte of one (with its flag), changed byte,
/// byte in a cluster, record position indexed and base byte searched; plain and cluster
/// variants, and plain ones in binary contexts ([`BINARY_APPROX_COSTS`]). Plain copies
/// whose flags the maps predict (levels 4-6) look a word up in them per byte: 2.4x the plain cost
/// per inexact byte. Those and the cluster variant fitted to one-thread decoding cycles of 403 text
/// deltas of tuning pairs, every approximate mode forced; on 589 deltas of 329 other tuning pairs,
/// measured time predicted 0.64x -> 0.97x (median) with predicted flags, 0.68-1.17x -> 0.72-1.03x
/// (p10-p90) with clusters (LOG 2026-11-06 core round 16).
const APPROX_COSTS: [u64; 6] = [21_542, 103, 2_970, 0, 0, 0];
const PREDICTED_APPROX_COSTS: [u64; 6] = [49_288, 250, 1_551, 0, 0, 0];
/// [`PREDICTED_APPROX_COSTS`] for copies of x86-64 code outside the binary-context loop (flags in
/// reference-field classes, [`crate::approx::Work::x86_code`]; the separated layout of PE files
/// mostly). Fitted, the rest of the model kept, to one-thread cycles of 80 level 4 decodes of x86
/// executables with such copies (54 tuning pairs of 3-25 MB, ELF, Mach-O and PE; the default
/// coding and the separated approximate modes forced), out of fold by program: predicted/measured
/// 0.83 -> 1.00 (p10-p90 0.79-0.88 -> 0.94-1.07); against the same pair's coding without
/// approximate copies, the ratio the cap compares, 0.86 -> 1.03 (LOG 2026-11-08 core round 23).
const MACHINE_PREDICTED_APPROX_COSTS: [u64; 6] = [68_840, 285, 2_345, 0, 0, 0];
const CLUSTER_COSTS: [u64; 6] = [19_154, 0, 4_413, 189, 317, 3];
const BINARY_APPROX_COSTS: [u64; 6] = [70_126, 167, 1_602, 0, 0, 0];
/// [`BINARY_APPROX_COSTS`] with flags the maps predict (levels 4-6): a map lookup per byte, 2.3x
/// the plain cost per inexact byte. Fitted to one-thread decoding cycles of 35 level 4 deltas
/// of x86 executables (ELF, Mach-O and PE builds of 20 programs, tuning pairs), the plain row
/// kept: predicted/measured 0.77 -> 0.99 (median, out of fold by program), p10-p90 0.69-0.89 ->
/// 0.91-1.11; the plain row there 1.01 (LOG 2026-11-07 core rounds 21-22).
const BINARY_PREDICTED_APPROX_COSTS: [u64; 6] = [101_142, 390, 224, 0, 0, 0];
/// The words layer's decoding beyond its inner delta's ([`crate::words`]), in cycles: building
/// the base's dictionary, per base byte, and restoring the new data, per byte.
#[cfg(feature = "words")]
pub(crate) fn words_cost(base_len: usize, new_len: usize) -> u64 {
    (WORDS_COSTS[0] * base_len as u64 + WORDS_COSTS[1] * new_len as u64) / COST_SCALE
}
/// [`words_cost`]'s rates in `1/COST_SCALE` cycles: 5.3 a base byte and 2.8 an output byte, the
/// medians of one-thread cycles over 54 tuning text bases of 20 KB-19 MB (p10-p90 3.9-7.7 and
/// 1.2-4.8; `research/examples/ndelta/wordsdec.rs`). A 616 KB source file's layer took 5 M cycles where its
/// inner delta took 2 M (LOG 2026-11-08 core round 23).
#[cfg(feature = "words")]
const WORDS_COSTS: [u64; 2] = [85, 45];
/// Context mixing's costs beyond the mixed models' row: per literal, per table entry (the
/// tables are sized to the output, [`crate::cm::table_bits`], and touched from fresh pages)
/// and per segment. Context-mixing deltas predicted 0.15x -> 0.91x of their measured time
/// (core round 16), 0.83x median, p10-p90 0.51-1.33 (round 19, out of fold).
const CM_COSTS: [u64; 3] = [34_668, 5, 7_522_014];
/// The mixed models' costs on binary data (no order-2 contexts) beyond its row's: per literal
/// without context mixing, per literal with it, and per segment with it (the tables, sized to
/// the output but stored packed as touched, cost nothing measurable per entry). Fitted with the
/// rest of the model kept to one-thread decoding cycles (least of 3) of 511 level 5 and 6 deltas
/// (with and without context mixing) of 76 executable pairs of 41 programs, 153 font pairs of 82
/// families and 2 DEX pairs of the tuning sets, out of fold by program (LOG 2026-11-14 hist
/// consolidation C3): executables predicted/measured
/// at level 6 0.49x -> 1.02x (median; |log| 0.76 -> 0.10), fonts 0.94x -> 0.99x (0.73 -> 0.41);
/// context mixing's own cost (level 6 against level 6 without it, 27 Android apps' DEX files, not
/// fitted) 1.13x. Before, binary data's literals were priced as without the mixed models, or
/// with text's order-2 seeding (64 KB of sample: small font deltas 4x their time). Where the
/// parse prices the mixed models, the choice of the mixed coding itself is not weighed
/// ([`Shared::code_ops_mixed`]); these costs reach the choices around it (approximate copies,
/// the level chain's bodies, the layers).
const MIXED_BINARY_COSTS: [u64; 3] = [4_956, 28_942, 5_266_272];
/// The mixed models' seeding per base byte they learn from (at most
/// [`crate::codec::O2_SAMPLE`]): their order-2 contexts start from what followed each byte pair
/// there: 1.6 M cycles with a 64 KB sample (with the row's seeding), where a 40-byte delta's
/// copies take 0.3 M.
/// With it, level 6's slowdown over the fastest candidate modelled/measured |log| 0.154 ->
/// 0.102 (median, out of fold by case), mixed deltas without context mixing predicted
/// 0.43-1.27x -> 0.50-1.29x (p10-p90), at worst 3.44x -> 1.95x.
const SEED_SAMPLE_COST: u64 = 307;
/// The fast layout's tables ([`crate::fast::TableWork`]): per context with a static table,
/// static table built, fitted table read, fitted table built, and symbol decoded without its
/// table.
const TABLE_COSTS: [u64; 5] = [26_102, 190_937, 17_370, 250_188, 2_188];
pub(crate) const COST_SCALE: u64 = 16;

/// `candidate` as a separated layout if it is smaller than `best` (whose decoding does
/// `best_work`) by `1/margin` of it and by enough to pay for decoding more slowly, else `best`.
fn clearly_smaller(
    best: (Vec<u8>, Layout),
    (best_work, price): (Work, Price),
    candidate: Option<Approximate>,
    margin: usize,
) -> Chosen {
    #[cfg(ndelta_knobs)]
    if crate::tune::get("ESTPRINT", 0) == 1 {
        let c = candidate.as_ref().map(|c| (c.coded.len(), c.work.cost(c.coded.len()), c.work));
        std::eprintln!(
            "NDTEST best {} {} {:?} cand {:?}",
            best.0.len(),
            best_work.cost(best.0.len()),
            best_work,
            c
        );
    }
    match candidate {
        Some(c) if forced(2, clearly_pays((c.coded.len(), &c.work), (best.0.len(), &best_work), price, margin)) => {
            ((c.coded, Layout::Separated), c.work, Some((best, best_work)))
        }
        _ => (best, best_work, None),
    }
}

/// Research (`NDT_FORCE`, the codings [`Work::cost`] is fitted to): whether to take coding `n`
/// (1 difference literals, 2 approximate copies, 3 the fast layout, 5 the separated layout; 4
/// and 5 refuse the fast one), forced on or off, else `wins`. Always `wins` without `ndelta_knobs`.
pub(super) fn forced(n: usize, wins: bool) -> bool {
    match (crate::tune::get("FORCE", 0), n) {
        (f, n) if f == n => true,
        (1 | 2, 1 | 2) | (4 | 5, 3) => false,
        _ => wins,
    }
}

/// Whether a coding of `size` bytes decoding with `work` is smaller than `best` by `1/margin` of
/// it and by enough to pay for decoding more slowly, also than `price.faster`.
fn clearly_pays((size, work): (usize, &Work), (best, best_work): (usize, &Work), price: Price, margin: usize) -> bool {
    let time = work.cost(size);
    size + best / margin < best
        && [Some((best, best_work.cost(best))), price.faster]
            .into_iter()
            .flatten()
            .all(|(other, other_time)| pays_for_time(price.rate, (size, time + price.outer), (other, other_time + price.outer)))
        // A segment's approximate copies are capped for the delta (`price_segments`): a segment
        // that hardly changed decodes 3x as slowly with them in executables, for 1% of the delta.
        && (price.cap.is_some_and(|(_, start)| start > 0) || price.capped(1, time, best_work.cost(best)))
}

/// [`clearly_pays`], or decoding faster than `best` by `1/margin` of its modelled time (a smaller
/// coding).
fn clearly_pays_or_faster(coding: (usize, &Work), (best, best_work): (usize, &Work), price: Price, margin: usize) -> bool {
    let time = best_work.cost(best);
    clearly_pays(coding, (best, best_work), price, margin)
        || (coding.1.cost(coding.0) + time / (margin as u64) < time && price.capped(1, coding.1.cost(coding.0), time))
}

/// A coding, its decoding work, and the coding (with its work) that approximate copies were
/// taken over, if they were.
pub(super) type Chosen = ((Vec<u8>, Layout), Work, Option<((Vec<u8>, Layout), Work)>);

/// A coding and, for a segment of a delta at a level that prices decoding time, its [`Timed`].
pub(super) type Coded = ((Vec<u8>, Layout), Option<Timed>);

/// A finished coding set aside for the level chain, with its modelled decoding time
/// ([`Shared::alternatives`]).
pub(crate) type SetAside = ((Vec<u8>, Layout), u64);

/// A coding and its modelled decoding time where the level prices it.
pub(crate) type Coding = ((Vec<u8>, Layout), Option<u64>);

/// A segment's modelled decoding time (beyond the delta's start) and, where it took
/// approximate copies, the coding without them and its time.
pub(crate) struct Timed {
    pub(super) time: u64,
    pub(super) without: Option<((Vec<u8>, Layout), u64)>,
}

/// `chosen` with its [`Timed`].
pub(super) fn timed((coding, work, passed): Chosen) -> Coded {
    let time = work.segment_cost(coding.0.len());
    let without = passed.map(|(other, work)| {
        let time = work.segment_cost(other.0.len());
        (other, time)
    });
    (coding, Some(Timed { time, without }))
}

/// Level 3's price for decoding time over the segments of a delta (`codings`, decoding from a
/// `base_len`-byte base): approximate copies, taken in each segment where smaller, are kept
/// where the delta's size `(1 + (s - 1) / price)` is smallest, `s` its modelled slowdown over
/// the delta without them, within the level's `cap` ([`Config::slowdown_cap`]), both times with
/// the decoding around the delta (`outer`, [`Config::outer_work`]): the segments that save the
/// most per unit of time first. A segment's own size and time are not the
/// delta's (a segment 1.9% smaller for a 6.5x slowdown of its own was 1.18x for the delta).
/// Returns the segments' modelled decoding time (beyond the delta's start and the decoding
/// around it), if all have one.
pub(super) fn price_segments(codings: &mut [(Vec<u8>, Layout)], timed: Vec<Option<Timed>>, (price, cap, outer): (usize, u16, u64), base_len: usize) -> Option<u64> {
    if timed.iter().all(|t| t.as_ref().is_none_or(|t| t.without.is_none())) || crate::tune::get("SEGPRICE", 1) == 0 {
        return timed.iter().map(|t| t.as_ref().map(|t| t.time)).sum();
    }
    let start = BASE_COST * base_len as u64 / COST_SCALE;
    let (mut size, mut time) = (0u64, start + outer);
    // Each segment that took approximate copies: what they save and what they cost; and its
    // coding without them.
    let (mut gains, mut withouts) = (Vec::new(), Vec::new());
    for (k, (coding, t)) in codings.iter().zip(timed).enumerate() {
        let t = t?;
        if let Some((without, faster)) = t.without {
            size += without.0.len() as u64;
            time += faster;
            let saved = without.0.len().saturating_sub(coding.0.len()) as u64;
            gains.push((k, saved, t.time.saturating_sub(faster)));
            withouts.push(without);
        } else {
            size += coding.0.len() as u64;
            time += t.time;
        }
    }
    // By bytes saved per unit of time, larger first (few segments: picked one at a time).
    let first = |a: (usize, u64, u64), b: (usize, u64, u64)| {
        (u128::from(a.1) * u128::from(b.2)).cmp(&(u128::from(b.1) * u128::from(a.2))).then(b.0.cmp(&a.0))
    };
    let mut left: Vec<usize> = (0..gains.len()).collect();
    let mut order = Vec::with_capacity(left.len());
    while let Some(i) = (0..left.len()).max_by(|&x, &y| first(gains[left[x]], gains[left[y]])) {
        order.push(left.swap_remove(i));
    }
    // `size (1 + (s - 1) / price)` scaled by `price` and the time without approximate copies.
    let price = price as u64;
    let fastest = time;
    let value = |size: u64, time: u64| u128::from(size) * u128::from((price - 1) * fastest + time);
    let (mut best, mut keep) = (value(size, time), 0);
    for (n, &(_, saved, slower)) in order.iter().map(|&g| &gains[g]).enumerate() {
        size -= saved;
        time += slower;
        // The level's cap on decoding time, for the delta (see `clearly_pays`).
        if !capped_at(1, cap, true, time, fastest) {
            break;
        }
        if value(size, time) < best {
            (best, keep) = (value(size, time), n + 1);
        }
    }
    #[cfg(ndelta_knobs)]
    if crate::tune::get("SEGPRINT", 0) == 1 {
        let g: Vec<_> = order.iter().map(|&g| gains[g]).collect();
        std::eprintln!("NDTSEG segments {} fastest {fastest} size {size} time {time} keep {keep} of {g:?}", codings.len());
    }
    // The kept segments' slowdowns on the time without approximate copies (the loop above may
    // have stopped at the cap before reaching the others).
    let time = fastest + order[..keep].iter().map(|&g| gains[g].2).sum::<u64>();
    for &g in &order[keep..] {
        codings[gains[g].0] = core::mem::replace(&mut withouts[g], (Vec::new(), Layout::Fast));
    }
    Some(time - start - outer)
}

/// How decoding time weighs in [`clearly_smaller`]: the level's [`Config::slowdown_price`]
/// (0: not at all), and the size and modelled decode time of a faster coding the candidate
/// must also beat, if any.
#[derive(Clone, Copy)]
pub(super) struct Price {
    pub(super) rate: usize,
    pub(super) faster: Option<(usize, u64)>,
    /// Where the level caps decoding time: [`Config::slowdown_cap`], and the modelled cycles
    /// that are not the coding's own (a segment's: the delta's start).
    pub(super) cap: Option<(u16, u64)>,
    /// The coding's share of [`Config::outer_work`] (by its bytes), which the cap and the price
    /// count.
    pub(super) outer: u64,
    /// Where [`approximate`] weighs all its choices ([`Config::approx_priced`]): the modelled
    /// time of the fastest coding it started from, against which the price and the cap weigh
    /// every candidate; else each is capped against the coding it would replace.
    pub(super) fastest: Option<u64>,
}

impl Config {
    /// Of bodies coded at this level and each level below it (`(size, modelled decoding time
    /// beyond the start)`, this level's first, then from a `base_len`-byte base), the one this
    /// level keeps: within its cap of the fastest, the smallest (weighed by the level's price
    /// where it prices its mixed models, [`Config::mixed_priced`], as the bodies differ mostly in
    /// those), the lower level on ties; `None` where the level does not cap decoding time
    /// (then the smallest is kept). By size alone a lower level's smaller body was kept however
    /// slowly it decoded (an ARM64 rg build at level 4: level 3's body at 2.1x the fastest
    /// candidate of level 4, whose own body had refused that coding). The words layer weighs
    /// its delta against the plain one the same way ([`crate::words`]): before, where a lower
    /// level's body was kept, the layer's delta won by size and decoded more slowly still (LOG
    /// 2026-11-07 core round 20). Research: `NDT_BODYCAP=0` by size alone, `NDT_BODYPRICE=1`
    /// priced at every level.
    pub(crate) fn chosen_body(self, bodies: &[(usize, u64)], base_len: usize) -> Option<usize> {
        self.chosen_body_with(bodies, base_len, None)
    }

    /// [`Config::chosen_body`], where body `default` (the default level's, coded under that
    /// level's own cap and price) is never refused for its decoding time: a level above the
    /// default decodes no slower than it where the user accepts its decode. The level's cap of a
    /// faster own body had refused it (level 4 of Go programs, which drop approximate copies for
    /// that cap: lazydocker x64 290 KB against level 3's 91 KB; lever panel proposal 3, exec
    /// round 76). Research: `NDT_DEFAULTFREE=0` capped as the others.
    pub(crate) fn chosen_body_with(self, bodies: &[(usize, u64)], base_len: usize, default: Option<usize>) -> Option<usize> {
        if crate::tune::get("BODYCAP", 1) == 0 {
            return None;
        }
        let (cap, _) = capped_from(self, 0)?;
        let start = decode_start(base_len);
        let fastest = bodies.iter().map(|b| b.1 + start).min()?;
        let priced = self.mixed_priced || crate::tune::get("BODYPRICE", 0) == 1;
        let rate = if priced { self.slowdown_price } else { 0 };
        // The decoding around the bodies (a layer's, [`Config::outer_work`]) on both sides, as
        // the cap counts it everywhere else.
        let price = Price { rate, faster: None, cap: Some((cap, 0)), outer: self.outer(), fastest: Some(fastest) };
        bodies
            .iter()
            .enumerate()
            .rev()
            .filter(|&(k, &(_, time))| default == Some(k) && crate::tune::get("DEFAULTFREE", 1) == 1 || price.capped(10, time + start, fastest))
            .min_by_key(|&(_, &(size, time))| price.weighed(size, time + start))
            .map(|(k, _)| k)
    }

    /// `pays` within the level's cap of `fastest` ([`capped_at`]) where the level caps decoding
    /// time ([`capped_from`]).
    pub(crate) fn capped(self, site: u8, pays: bool, time: u64, fastest: u64) -> bool {
        let outer = self.outer();
        capped_from(self, 0).map_or(pays, |(cap, _)| capped_at(site, cap, pays, time + outer, fastest + outer))
    }
}

/// The modelled cycles of a decoding's start and its `base_len`-byte base, which the times of
/// [`Config::chosen_body`]'s bodies leave out.
pub(crate) fn decode_start(base_len: usize) -> u64 {
    (start_cost() + BASE_COST * base_len as u64) / COST_SCALE
}

/// [`Price::cap`] for a coding at `cfg`'s level: decoding time is capped where the level
/// prices it.
pub(super) fn capped_from(cfg: Config, start: u64) -> Option<(u16, u64)> {
    (cfg.slowdown_price > 0 && cfg.slowdown_cap > 0).then_some((cfg.slowdown_cap, start))
}

impl Price {
    /// Whether a coding decoding in `time` is within the cap of the fastest coding (`replaced`:
    /// the time of the coding it would replace, where no fastest is fixed); `site`: see
    /// [`capped_at`].
    fn capped(self, site: u8, time: u64, replaced: u64) -> bool {
        self.cap.is_none_or(|(cap, start)| {
            let fastest = self.fastest.unwrap_or_else(|| {
                let faster = self.faster.filter(|_| crate::tune::get("CAPREF", 0) == 1);
                faster.map_or(u64::MAX, |f| f.1).min(replaced)
            });
            capped_at(site, cap, true, time.saturating_sub(start) + self.outer, fastest.saturating_sub(start) + self.outer)
        })
    }

    /// `size (1 + (s - 1) / rate)` for a coding decoding in `time`, `s` its slowdown over
    /// `fastest`, scaled by [`Price::unit`]; the size alone without a price or a fixed fastest.
    fn weighed(self, size: usize, time: u64) -> u128 {
        let slower = match self.fastest {
            Some(fastest) if self.rate > 0 => time.saturating_sub(fastest),
            _ => 0,
        };
        size as u128 * u128::from(self.unit() + slower)
    }

    /// The weight of a coding decoding as fast as `fastest`, per byte (the decoding around the
    /// coding, [`Price::outer`], counted in its time).
    fn unit(self) -> u64 {
        match self.fastest {
            Some(fastest) if self.rate > 0 => self.rate as u64 * (fastest + self.outer).max(1),
            _ => 1,
        }
    }
}

/// Whether a coding of `size` bytes that decodes in `time` beats one of `other` bytes in
/// `other_time`: `size (1 + (s - 1) / SLOWDOWN_PRICE) < other` for its slowdown `s`.
pub(super) fn pays_for_time(price: usize, (size, time): (usize, u64), (other, other_time): (usize, u64)) -> bool {
    if price == 0 {
        return true;
    }
    let price = price as u64;
    let other_time = other_time.max(1);
    let slower = time.saturating_sub(other_time);
    let size = size as u128 * u128::from(price * other_time + slower);
    size < other as u128 * u128::from(price * other_time)
}

/// At levels 1-3 a coding is taken over the coding it replaces only where its modelled decoding
/// time ([`Work::cost`]) is at most `SLOWDOWN_CAP` percent of that one's ([`capped_at`]'s sites),
/// however much smaller it is; within that the level's price ([`Config::slowdown_price`]) weighs
/// size and time as before. Not capped (priced only, or untimed), as main applies it
/// (consolidation C7; every enforcement measured worse: exec round 53, rule 2, branch
/// exec-held-cap): x86 approximate field runs and `--stream` frames; the font layer
/// (`NDT_FONTCAP`, 0); level 3's containers; the base64 layer (unpriced); the xz layer. The price alone is linear in the slowdown: level 3's `1 + (s - 1) / 20`
/// took a 3.5 MB script 15% smaller at 4-4.85x the decode cycles. At levels 0-3 decoding speed
/// comes first (user, 2026-11-06). Encoder only. The other is the coding the choice replaces
/// (approximate copies, difference literals: the adaptive coding; a joined stream: the
/// segments, and the other way round; a layer or filter: the delta without it), not the fast
/// layout where the level took the adaptive one by its slack (research `NDT_CAPREF=1`: that
/// refused what the price took and left the adaptive coding, still slower than the fast one).
pub(super) const SLOWDOWN_CAP: u16 = 125;

/// Whether `time` is within `cap` percent of `fastest` (modelled cycles; 0: no cap).
fn within_cap(time: u64, fastest: u64, cap: u16) -> bool {
    cap == 0 || u128::from(time) * 100 <= u128::from(fastest) * u128::from(cap)
}

/// `pays` (a choice of a coding decoding in `time` the level would make) where `time` is
/// within `cap` percent of `fastest` ([`Config::slowdown_cap`]). Research: `NDT_CAP=0` turns
/// the cap off; `NDT_CAPPRINT=1` prints every choice it refuses with its `site` (1 approximate
/// copies, 2 difference literals, 3 the adaptive layout, 5 a joined stream, 6 segments for a
/// joined stream, 7 signature hashing, 8 the font layer, 9 the mixed literal models, 10 the body
/// of another level).
pub(crate) fn capped_at(site: u8, cap: u16, pays: bool, time: u64, fastest: u64) -> bool {
    let within = within_cap(time, fastest, cap) || crate::tune::get("CAP", 1) == 0;
    #[cfg(ndelta_knobs)]
    if pays && !within_cap(time, fastest, cap) && crate::tune::get("CAPPRINT", 0) == 1 {
        std::eprintln!("NDTCAP {site} {time} {fastest}");
    }
    #[cfg(not(ndelta_knobs))]
    let _ = site;
    pays && within
}

/// The [`Config::slowdown_cap`] a level has by default, by [`crate::Options`]' own level (level 4:
/// 5 and 8, its `single` bit): what [`crate::Options::max_slowdown`] packs as not asked.
pub(crate) const fn level_slowdown_cap(own_level: u8) -> u16 {
    match own_level {
        0..=3 => SLOWDOWN_CAP,
        5 => SIZE_SLOWDOWN_CAP,
        6 => SMALLEST_SLOWDOWN_CAP,
        // 5 | 8: level 4.
        _ => LEVEL4_SLOWDOWN_CAP,
    }
}

/// Level 4's [`Config::slowdown_cap`]: the level between the default and the size-first ones
/// may decode half again as slowly as the fastest candidate for a smaller delta.
pub(super) const LEVEL4_SLOWDOWN_CAP: u16 = 150;

/// The [`Config::slowdown_cap`] of level 5, which puts size first: four times the fastest
/// candidate's decoding time. Before, nothing bounded it: 24 of 5,650 tuning text deltas at
/// level 5 decoded 4-19x as slowly as the fastest candidate (LOG 2026-11-06 core round 15).
pub(super) const SIZE_SLOWDOWN_CAP: u16 = 400;

/// Level 6's [`Config::slowdown_cap`]: the smallest deltas, slower to decode, ten times the
/// fastest candidate's time. Context mixing, which makes them the smallest, decodes about 2.4 K
/// cycles a literal: under level 5's 4x cap it was refused on two thirds of the tuning text
/// pairs and level 6 came within 1.1% of level 5 (LOG 2026-11-06 core round 17). Level 6 is the
/// smallest level within this cap (user decision D9, 2026-11-19: for faster decoding, level 5),
/// but some of its choices are made by size alone, whatever their decoding time: context
/// mixing and the mixed models on binary data parsed for them ([`Shared::code_ops_mixed`]), the
/// font layer (`NDT_FONTCAP`), the container layer ([`crate::container_price`]) and the call-site
/// layer (no plain alternative is coded).
pub(super) const SMALLEST_SLOWDOWN_CAP: u16 = 1000;

/// [`Shared::parse_window`]'s floor, log2: 128 KiB, and at levels 0-1 1 MiB.
pub(super) const MIN_PARSE_WINDOW_LOG: usize = 17;
pub(super) const GREEDY_PARSE_WINDOW_LOG: usize = 20;

/// Level 3's [`Config::slowdown_price`], from its fast-layout slack: the adaptive layout,
/// decoding about 1.6x as slowly, must be 3% smaller (`3% / 0.6 = 1/20` per unit of slowdown).
pub(crate) const SLOWDOWN_PRICE: usize = 20;

/// Level 1's [`Config::slowdown_price`], from its fast-layout slack as level 3's: 25% for 1.6x
/// (`0.6 / 25% = 2.4`, rounded toward speed; level 2 codes text in the fast layout only).
/// Before, level 1 took difference literals by size alone, approximate copies 1/16 smaller: 22
/// of 2,330 tuning pairs of fair12-14 at 2.97x the decode instructions in the median (up to
/// 5.9x) for 9% smaller deltas, also 0.5% smaller ones at 1.3-1.5x the cycles; a history of a
/// 270 KB table 2.3x smaller deltas at 5x the cycles. So, the 29 changed tuning pairs decode
/// in 0.60x the cycles at the median for 4% larger deltas; 2 decode more slowly (LOG 2026-11-06).
pub(super) const FAST_SLOWDOWN_PRICE: usize = 2;
