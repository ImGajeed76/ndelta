//! Writing operations in the inline, separated and approximate layouts.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// The start of an inline coding with `capacity` bytes reserved: nothing for the plain
/// models, else the separated layout's header of mode [`LiteralMode::Inline`] naming them.
#[allow(clippy::disallowed_methods)] // encoder: the coding's room, its callers' estimate of its size
pub(super) fn inline_header(models: InlineModels, capacity: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(capacity);
    if !models.plain() {
        crate::write_varint(
            &mut out,
            (models.bits() << crate::codec::MODE_BITS) | LiteralMode::Inline as u64,
        );
    }
    out
}

/// The cost class of a coding in `layout`: a separated layout's header says whether its
/// literals are inline (with other models) or apart.
pub(super) fn cost_layout(coded: &[u8], layout: Layout, models: InlineModels) -> CostLayout {
    match layout {
        Layout::Inline => CostLayout::Inline,
        Layout::Fast => CostLayout::Fast,
        Layout::Separated => {
            let inline = crate::read_varint(coded).ok().and_then(|(h, _)| {
                LiteralMode::from_bits(h & ((1 << crate::codec::MODE_BITS) - 1)).ok()
            });
            match inline {
                // The decoder's loop: binary contexts, mixed literals, else the plain one (also
                // for exact target distances or dictionary words alone).
                Some(mode) if mode.inline() && models.binary => CostLayout::InlineBinary,
                // Text's mixed models (order-2 contexts); binary data's are priced apart
                // ([`Work::mixing`]).
                Some(mode) if mode.inline() && models.mixed && models.order2 => CostLayout::InlineModels,
                Some(mode) if mode.inline() => CostLayout::Inline,
                Some(LiteralMode::Diffs) if models.exact_targets => CostLayout::SeparatedDiffs,
                _ => CostLayout::Separated,
            }
        }
    }
}

/// Approximate copies of machine code (`chained`, absolute operations), as they are and
/// extended along their diagonals, each coded with inline literals and the change flags
/// [`inline_flags`] picks: the smaller one, if below `limit` bytes. On the binary sets the
/// smaller of the two came within 0.3% of the smallest of every variant.
pub(super) fn machine_copies(
    base: &[u8],
    new: &[u8],
    chained: &[(Option<Src>, usize)],
    cursor: usize,
    limit: usize,
    models: InlineModels,
) -> Option<Approximate> {
    let mut smallest: Option<Approximate> = None;
    // Each coding of canonical operations with the change flags of their absolute ones.
    let mut code = |mode: LiteralMode, ops: &[(Option<Src>, usize)]| {
        let limit = smallest.as_ref().map_or(limit, |a| a.coded.len());
        if let Some(coded) = encode_approximate(base, new, ops, cursor, mode, (limit, None), models)
            && coded.coded.len() < limit
        {
            smallest = Some(coded);
        }
    };
    code(inline_flags(base, new, chained), &canonical_ops(chained, cursor));
    // Extended after the first coding, which does not read it (and without a copy of
    // `chained`): two operation lists fewer at its peak. Where nothing extends, the second
    // coding would be the first again.
    let extended = extend_forward(base, new, chained);
    if extended != chained {
        code(inline_flags(base, new, &extended), &canonical_owned(extended, cursor));
    }
    smallest
}

/// The inline approximate mode whose change flags [`plain_flags_fit`] finds cheaper for the
/// absolute operations `ops`.
pub(super) fn inline_flags(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> LiteralMode {
    if plain_flags_fit(base, new, ops) {
        LiteralMode::InlineApproximate
    } else {
        LiteralMode::InlineApproximateAhead
    }
}

/// Base copies on one diagonal with a few bytes between them merged, those bytes coded as
/// literals (differences from the base when that is smaller): `None` if few merge. `binary`:
/// not text, whose difference literals decode at a cost of their own ([`CostLayout::SeparatedDiffs`]).
pub(super) fn difference_literals(
    base: &[u8],
    new: &[u8],
    absolute: &[(Option<Src>, usize)],
    cursor: usize,
    similar: usize,
    binary: bool,
) -> Option<(Vec<u8>, Work)> {
    let merged = canonical_owned(merge_diagonals(base, new, absolute, false, MIN_JOINS, MERGE_RECENT, similar)?, cursor);
    let literals = merged
        .iter()
        .filter(|op| op.0.is_none())
        .map(|op| op.1)
        .sum();
    let coded = encode_separated(base, new, &merged, literals, cursor);
    let models = InlineModels { exact_targets: binary, ..InlineModels::PLAIN };
    let work = Work::of(&merged, base.len(), new.len()).with_layout(cost_layout(&coded, Layout::Separated, models));
    Some((coded, work))
}

/// The coding of the fastest level's binary parse: the fast layout with approximate copies,
/// chained along diagonals where that removes enough operations, else as parsed (the parse
/// itself follows diagonals approximately). With `race`, the same operations also in the
/// separated layout (adaptive inline literals and approximate copies), kept if the fast one
/// is `RACE_MARGIN`% larger: about 10% smaller on binaries (a quarter on Go's), but three
/// times slower to decode. `weigh_gaps` (level 2): its fields placed both by candidates and
/// by gaps, and the cheaper kept with decoding time weighed (see `fast::encode_approx`).
pub(super) fn scan_coding(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    race: bool,
    weigh_gaps: bool,
) -> (Vec<u8>, Layout) {
    let chained =
        machine_ops(base, new, ops, cursor).map(|(chained, _)| canonical_owned(chained, cursor));
    let ops = chained.as_deref().unwrap_or(ops);
    let coded = crate::fast::encode_approx(base, new, ops, cursor, weigh_gaps);
    if race && !random_literals(new, ops) {
        let mode = inline_flags(base, new, &absolute_ops(ops, cursor));
        // At most the coding's own length: a `usize`.
        #[allow(clippy::cast_possible_truncation)]
        let limit = (crate::times(coded.len(), 100) / (100 + RACE_MARGIN) as u64) as usize;
        if let Some(separated) =
            encode_approximate(base, new, ops, cursor, mode, (limit, None), InlineModels::PLAIN)
            && separated.coded.len() < limit
        {
            return (separated.coded, Layout::Separated);
        }
    }
    (coded, Layout::Fast)
}

/// Whether literals make up most of `new` (as coded by `ops`) and look random: compressed
/// data, which the separated layout's adaptive literals cannot code smaller, only slower.
fn random_literals(new: &[u8], ops: &[(Option<Src>, usize)]) -> bool {
    let mut counts = [0u32; 256];
    let (mut literals, mut sampled, mut i) = (0usize, 0u32, 0usize);
    for &(src, len) in ops {
        if src.is_none() {
            literals += len;
            // Up to 64 KiB of literal bytes, spread over the runs.
            for &b in new[i..i + len].iter().step_by((len >> 12).max(1)).take(1 << 12) {
                counts[usize::from(b)] += 1;
                sampled += 1;
            }
        }
        i += len;
    }
    if literals * 2 < new.len() || sampled < 4096 {
        return false;
    }
    let total = f64::from(sampled);
    let bits: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = f64::from(c) / total;
            -p * crate::math::log2(p)
        })
        .sum();
    bits >= RANDOM_LITERAL_BITS
}

/// Order-0 entropy (bits per byte) from which [`random_literals`] calls literals random.
const RANDOM_LITERAL_BITS: f64 = 7.5;

/// How much larger (percent) the fast layout may be than the separated one and still be kept
/// in [`scan_coding`]: on binaries at 8 threads, 15% kept two thirds of what the smaller of
/// both saves (-7% against -12%) at under twice the fast layout's decoding time (three times
/// for the smaller of both).
const RACE_MARGIN: usize = 15;

/// Approximate copies of machine code, if chaining along diagonals removes enough of the
/// operations (absolute operations), the likelier smaller first: chained, and those extended
/// along the diagonals.
fn machine_ops(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
) -> Option<(Ops, Ops)> {
    let chained = (ops.len() >= QUICK_MIN_OPS)
        .then(|| {
            merge_diagonals(
                base,
                new,
                &absolute_ops(ops, cursor),
                true,
                MIN_JOINS,
                MERGE_RECENT,
                MERGE_SIMILAR,
            )
        })
        .flatten()
        .filter(|chained| crate::times(chained.len(), 100) < crate::times(ops.len(), APPROXIMATE_SHARE))?;
    // Extending copies along their diagonals pays where it turns literals and operations into
    // few changed bytes; where it overrides exact copies with a worse diagonal, it costs.
    let extended = extend_forward(base, new, &chained);
    let (before, after) = (
        mismatches(base, new, &chained),
        mismatches(base, new, &extended),
    );
    let removed = before.1.saturating_sub(after.1) + chained.len().saturating_sub(extended.len());
    let (first, second) =
        if after.0.saturating_sub(before.0) * EXTEND_CHANGED < removed * EXTEND_REMOVED {
            (extended, chained)
        } else {
            (chained, extended)
        };
    Some((first, second))
}

/// [`plain_flags_fit`] looks at every this many copies.
const FLAG_SAMPLE: usize = 8;

/// Whether the change flags of approximate copies cost less in the context of the whole
/// base byte before than in that of the high halves of the bytes before and after (machine
/// code differs in which predicts its changed addresses better), estimated from the entropy
/// of the flags per context over the copied bytes of every `FLAG_SAMPLE`th of the absolute
/// operations.
#[allow(clippy::cast_precision_loss)]
fn plain_flags_fit(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> bool {
    let mut plain = [[0u32; 2]; 256];
    let mut ahead = [[0u32; 2]; 256];
    let mut o = 0;
    for (n, &(src, len)) in ops.iter().enumerate() {
        if let Some(Src::Base(offset)) = src
            && n % FLAG_SAMPLE == 0
        {
            for k in 1..len.saturating_sub(1) {
                let q = offset + k;
                let changed = usize::from(new[o + k] != base[q]);
                let before = base[q - 1];
                plain[usize::from(before)][changed] += 1;
                ahead[usize::from((before & 0xf0) | (base[q + 1] >> 4))][changed] += 1;
            }
        }
        o += len;
    }
    let bits = |table: &[[u32; 2]; 256]| -> f64 {
        table
            .iter()
            .map(|&[same, changed]| {
                let (same, changed) = (f64::from(same), f64::from(changed));
                let total = same + changed;
                let bits = |x: f64| if x > 0.0 { x * crate::math::log2(total / x) } else { 0.0 };
                bits(same) + bits(changed)
            })
            .sum()
    };
    bits(&plain) < bits(&ahead)
}


/// Chaining along diagonals must leave fewer than this percentage of the operations for
/// [`scan_coding`] to take approximate copies.
const APPROXIMATE_SHARE: usize = 65;

/// The extension is taken if the bytes it newly changes, times `EXTEND_CHANGED`, are fewer
/// than the literals and operations it removes, times `EXTEND_REMOVED`.
const EXTEND_CHANGED: usize = 10;
const EXTEND_REMOVED: usize = 17;

/// Bytes of absolute operations' base copies that differ from the base, and literals.
fn mismatches(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> (usize, usize) {
    let (mut changed, mut literals, mut o) = (0, 0, 0);
    for &(src, len) in ops {
        match src {
            None => literals += len,
            Some(Src::Base(offset)) => {
                changed += differing_bytes(&base[offset..offset + len], &new[o..o + len]);
            }
            Some(_) => {}
        }
        o += len;
    }
    (changed, literals)
}

/// The approximate candidates tried after the first (`first`, from `chained`: `None` in
/// the variants), each operation list made once, from `absolute` and `chained` (taken, each
/// freed once no list needs it): the look-ahead variant of it, and the rest of its family (records when `similar` is the text
/// threshold), plus on machine code the variants [`machine_copies`] picks from. Only the
/// levels that `search` every variant try the extended records, which never won over the
/// others on the text sets, and the inline variants of machine code; the fastest level
/// (`quick`) also leaves out the look-ahead and forward-extended variants on archives, and
/// the look-ahead one on text segments of `QUICK_AHEAD_MAX` bytes or more.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // a few variants, and lists of operations of one stream (`crate::stream_held`)
pub(super) fn later_variants(
    base: &[u8],
    new: &[u8],
    absolute: Ops,
    chained: Ops,
    cursor: usize,
    similar: usize,
    (quick, search): (bool, bool),
) -> Variants {
    let mut variants = Vec::with_capacity(6);
    // The look-ahead flags pay off on plain text and tables, hardly on archives (zero
    // padding).
    let archive = quick && similar == TEXT_MERGE_SIMILAR && padded(new);
    // On large text at the fastest level the look-ahead flags took up to four times as long
    // as the clusters, and never ended up the smallest on the text sets.
    let large = quick && similar == TEXT_MERGE_SIMILAR && new.len() >= QUICK_AHEAD_MAX;
    if !archive && !large {
        variants.push((None, LiteralMode::ApproximateAhead));
    }
    // Each list is made from what it needs, which is freed as soon as no other list needs it:
    // the variants are coded with only their own lists held.
    if similar != TEXT_MERGE_SIMILAR {
        drop(absolute);
        let absolute_extended = extend_forward(base, new, &chained);
        drop(chained);
        variants.push((None, LiteralMode::Approximate));
        variants.push((Some(0), LiteralMode::Approximate));
        variants.push((Some(0), LiteralMode::ApproximateAhead));
        if search && !quick {
            variants.push((None, LiteralMode::InlineApproximate));
            variants.push((Some(0), inline_flags(base, new, &absolute_extended)));
        }
        return (vec![canonical_owned(absolute_extended, cursor)], variants);
    }
    // Forward extension saved nothing on the archive slices it was tuned on, but halves large
    // source tarballs (llvm, linux) for about 7% of the encode time.
    let mut lists = vec![canonical_owned(extend_forward(base, new, &chained), cursor)];
    let records = merge_diagonals(
        base,
        new,
        &absolute,
        true,
        MIN_JOINS,
        MERGE_RECENT_RECORDS,
        similar,
    )
    .unwrap_or(chained);
    drop(absolute);
    if search {
        lists.push(canonical_owned(extend_forward(base, new, &records), cursor));
    }
    lists.push(canonical_owned(records, cursor));
    variants.extend((0..lists.len()).map(|k| (Some(k), LiteralMode::ApproximateClusters)));
    (lists, variants)
}

/// [`later_variants`]' operation lists, each made once, and the variants: each one of the
/// lists (`None`: the first variant's operations) and a literal mode.
type Variants = (Vec<Ops>, Vec<(Option<usize>, LiteralMode)>);

/// Text segments from this size on skip the look-ahead approximate variant at the fastest
/// level.
const QUICK_AHEAD_MAX: usize = 1 << 20;

/// Approximate copies must make the delta smaller by at least `1/APPROXIMATE_MARGIN`, or
/// `1/QUICK_APPROXIMATE_MARGIN` at the fastest level.
pub(super) const APPROXIMATE_MARGIN: usize = 32;
pub(super) const QUICK_APPROXIMATE_MARGIN: usize = 16;

/// Order-0 entropy of `data` in bits.
#[allow(clippy::cast_precision_loss)]
pub(super) fn order0_bits(data: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for &b in data {
        counts[usize::from(b)] += 1;
    }
    let n = data.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let c = f64::from(c);
            c * crate::math::log2(n / c)
        })
        .sum()
}

/// The inline coding of `ops` (with its layout: inline codings with other models are a
/// separated layout), or the separated one if there are enough literals for it to be smaller.
pub(super) fn inline_or_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: usize,
    cursor: usize,
    inline: (Vec<u8>, Layout),
) -> (Vec<u8>, Layout) {
    if literals < SEPARATE_MIN_LITERALS {
        return inline;
    }
    let separated = encode_separated(base, new, ops, literals, cursor);
    if forced(5, separated.len() < inline.0.len()) {
        (separated, Layout::Separated)
    } else {
        inline
    }
}

/// Bytes by which the fast layout may be larger, on top of the level's percentage.
pub(super) const FAST_SLACK_BYTES: usize = 2;
/// [`Config::fast_slack`] of level 2: text always in the fast layout, which decodes about
/// three times as fast as the adaptive one (records of a 6 MB CSV: 411 KB in 12 ms against
/// 259 KB in 28 ms).
pub(super) const FAST_ALWAYS: u16 = u16::MAX;

/// [`Config::copy_price`] at level 2: 2 bits.
pub(super) const COPY_PRICE: u32 = 2 << crate::rc::PRICE_FRAC;

/// The greedy parser codes literal-heavy deltas with separate literals without comparing.
pub(super) const SEPARATE_ONLY_LITERALS: usize = 64 << 10;

/// Codes recorded `ops` with literals inline, as the decoder's default layout expects.
pub(super) fn encode_inline(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    models: InlineModels,
) -> Vec<u8> {
    let enc = Encoder::new(inline_header(models, 16 + new.len() / 8));
    write_inline(base, new, ops, cursor, enc, None, Limits::size(usize::MAX), models).unwrap_or_default().0
}

/// Inline codings with fewer dictionary words are made without them, and the fast layout's
/// first form also without them.
pub(crate) const FEW_WORDS: usize = 8;

/// Soft source weights ([`crate::soft`]) take a byte of the models' header; they start
/// from no knowledge and save about that after 48-64 weighed distances (median of 435
/// tuning text deltas at level 5: 0.2 bits after 8, 6.8 after 48, 12 after 64).
pub(crate) const FEW_SOFT: usize = 64;

/// `ops` as the layouts without dictionary words take them.
pub(super) fn plain_ops(ops: Ops) -> Ops {
    without_words(&ops).unwrap_or(ops)
}

/// [`without_words`] where `ops` have fewer than [`FEW_WORDS`] dictionary words, else `None`
/// without making it: with many words the fast layout held that copy through all its codings
/// for nothing (a stored zip of text and programs at level 3: 172 MB).
pub(crate) fn without_few_words(ops: &[(Option<Src>, usize)]) -> Option<Ops> {
    let mut words = ops.iter().filter(|op| is_word(op));
    if words.next().is_none() || words.nth(FEW_WORDS - 2).is_some() {
        return None;
    }
    without_words(ops)
}

/// `ops` with their dictionary words as literals, if they have any.
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(crate) fn without_words(ops: &[(Option<Src>, usize)]) -> Option<Ops> {
    if !has_words(ops) {
        return None;
    }
    let mut out: Ops = Vec::with_capacity(ops.len());
    for &(src, len) in ops {
        let src = src.filter(|&s| crate::codec::word_ref(s).is_none());
        match (out.last_mut(), src) {
            (Some((None, run)), None) => *run += len,
            _ => out.push((src, len)),
        }
    }
    Some(out)
}

fn has_words(ops: &[(Option<Src>, usize)]) -> bool {
    ops.iter().any(is_word)
}

/// How many dictionary words `ops` has.
pub(crate) fn word_count(ops: &[(Option<Src>, usize)]) -> usize {
    ops.iter().filter(|op| is_word(op)).count()
}

fn is_word(op: &(Option<Src>, usize)) -> bool {
    op.0.is_some_and(|s| crate::codec::word_ref(s).is_some())
}

/// The inline coding of `ops` after what `enc` holds, with approximate base copies if
/// `approx` is given; `None` as soon as it would exceed `limit` bytes.
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
fn write_inline(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    mut enc: Encoder,
    mut approx: Option<crate::approx::Approx>,
    limit: Limits<'_>,
    models: InlineModels,
) -> Option<(Vec<u8>, crate::approx::Work)> {
    let start = enc.len();
    let mut checked = 0u32;
    let mut model = model();
    model.set_up(models, base, new.len());
    model.seed_encoder_literals(base);
    model.predict_lengths(approx.is_none());
    let mut st = State::at(cursor);
    let mut i = 0;
    #[cfg(ndelta_research)]
    stats::op_log(u32::MAX, new.len() as u32, 0.0);
    for &(src, len) in ops {
        #[cfg(ndelta_research)]
        let before = enc.bits();
        match src {
            None => {
                for p in i..i + len {
                    #[cfg(ndelta_research)]
                    let lit_before = enc.bits();
                    let matched = st.match_byte(base, &new[..p]);
                    model.encode_literal(
                        &mut enc,
                        &mut st,
                        (
                            crate::codec::lit_pair(new, p),
                            model.literal_slot(new, p),
                            crate::codec::older_bytes(new, p),
                        ),
                        new[p],
                        matched,
                    );
                    #[cfg(ndelta_research)]
                    stats::op_log(p as u32, 0, enc.bits() - lit_before);
                }
            }
            Some(src) => {
                let offset = st.base_offset(src);
                let ctx = crate::codec::lit_pair(new, i);
                model.encode_copy(&mut enc, &mut st, (src, len), ctx, (base, &new[..i]));
                if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                    approx.encode(&mut enc, base, offset, &new[i..i + len], i);
                }
                #[cfg(ndelta_research)]
                stats::op_log(i as u32, len as u32, enc.bits() - before);
            }
        }
        checked += 1;
        if enc.len() > limit.size || (checked.is_multiple_of(32) && limit.passed(enc.len(), approx.as_ref())) {
            give(&mut model);
            give_approx(approx);
            return None;
        }
        i += len;
    }
    give(&mut model);
    let work = approx.as_ref().map(crate::approx::Approx::encoder_work).unwrap_or_default();
    give_approx(approx);
    Some((enc.finish(start), work))
}

/// Sizes of `ops` coded as two streams: literal runs and copies, and the literals with the
/// inline models.
#[cfg(ndelta_research)]
pub(super) fn split_sizes(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    models: InlineModels,
) -> (usize, usize) {
    let (mut ops_model, mut lit_model) = (Model::new(), Model::new());
    ops_model.set_up(models, base, new.len());
    lit_model.set_up(models, base, new.len());
    lit_model.seed_encoder_literals(base);
    let (mut a, mut b) = (Encoder::new(Vec::new()), Encoder::new(Vec::new()));
    let mut st = State::at(cursor);
    let (mut i, mut run) = (0, 0);
    for &(src, len) in ops {
        match src {
            None => run += len,
            Some(src) => {
                let mut ost = st;
                ops_model.encode_literal_run(&mut a, &mut ost, run);
                for p in i - run..i {
                    let matched = st.match_byte(base, &new[..p]);
                    let ctx = (
                        crate::codec::lit_pair(new, p),
                        lit_model.literal_slot(new, p),
                        crate::codec::older_bytes(new, p),
                    );
                    lit_model.encode_split_literal(&mut b, ctx, new[p], matched);
                    st.push_literal();
                }
                run = 0;
                ops_model.encode_copy_body(&mut a, &mut st, (src, len), (base, &new[..i]));
            }
        }
        i += len;
    }
    ops_model.encode_literal_run(&mut a, &mut { st }, run);
    for p in i - run..i {
        let matched = st.match_byte(base, &new[..p]);
        let ctx = (
            crate::codec::lit_pair(new, p),
            lit_model.literal_slot(new, p),
            crate::codec::older_bytes(new, p),
        );
        lit_model.encode_split_literal(&mut b, ctx, new[p], matched);
        st.push_literal();
    }
    (a.finish(0).len(), b.finish(0).len())
}

/// Literal deltas smaller than this always stay inline; their decode speed does not matter.
pub(super) const SEPARATE_MIN_LITERALS: usize = 1024;

/// Codes `ops` with the literals in a separate block-coded stream.
///
/// The literals are stored either as they are or, when that looks cheaper, as differences
/// from the base bytes on the diagonal of the last copy (bsdiff's trick: recompiled code
/// changes many addresses by the same amount).
#[allow(clippy::disallowed_methods)] // encoder: the literals of one stream, held
pub(super) fn encode_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: usize,
    cursor: usize,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(literals);
    let mut diffs = Vec::with_capacity(literals);
    let mut st = State::at(cursor);
    let mut i = 0;
    for &(src, len) in ops {
        match src {
            None => {
                let from = st.diagonal_start();
                for (k, &b) in new[i..i + len].iter().enumerate() {
                    bytes.push(b);
                    diffs.push(b.wrapping_sub(base.get(from + k).copied().unwrap_or(0)));
                }
                st.push_literals(len);
            }
            Some(src) => st.apply(src, len),
        }
        i += len;
    }
    if order0_bits(&diffs) < order0_bits(&bytes) {
        write_separated(
            base,
            new,
            ops,
            &diffs,
            LiteralMode::Diffs,
            cursor,
            Limits::size(usize::MAX),
            InlineModels::PLAIN,
        )
    } else {
        write_separated(
            base,
            new,
            ops,
            &bytes,
            LiteralMode::Raw,
            cursor,
            Limits::size(usize::MAX),
            InlineModels::PLAIN,
        )
    }
    .unwrap_or_default()
    .0
}

/// Codes `ops` whose base copies may differ from the base, with approximate copies; `None`
/// as soon as the output would exceed `limit` bytes.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // encoder: the literals of one stream, held
pub(super) fn encode_approximate(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    mode: LiteralMode,
    (limit, stop): (usize, Option<Refusal<'_>>),
    models: InlineModels,
) -> Option<Approximate> {
    // Research (`NDT_APXMODE=m`, for fitting the approximate rows): every approximate coding in
    // literal mode `m - 1` (2-6), also where only one is coded (an approximate parse).
    let mode = match crate::tune::get("APXMODE", 0).checked_sub(1) {
        Some(m @ 2..=6) => LiteralMode::from_bits(m as u64).unwrap_or(mode),
        _ => mode,
    };
    let mut bytes = Vec::new();
    let mut i = 0;
    for &(src, len) in ops {
        if src.is_none() && !mode.inline() {
            bytes.extend_from_slice(&new[i..i + len]);
        }
        i += len;
    }
    let work = Work {
        layout: match (mode.inline(), models.binary) {
            (true, true) => CostLayout::InlineBinaryApprox,
            (true, false) => CostLayout::InlineApprox,
            (false, _) => CostLayout::SeparatedApprox,
        },
        clusters: mode == LiteralMode::ApproximateClusters,
        // As `Approx::predicting` sets it.
        predicted: models.predicted && mode != LiteralMode::ApproximateClusters,
        ..Work::of(ops, base.len(), new.len())
    }
    .mixing(models);
    let limits = Limits { size: limit, time: stop.map(|stop| (work, stop)) };
    let (coded, approx) = write_separated(base, new, ops, &bytes, mode, cursor, limits, models)?;
    Some(Approximate { coded, work: Work { approx, ..work } })
}

/// Where an approximate coding stops: past `size` bytes, or where what it has coded is already
/// refused for its size and modelled decoding time (`time`: the work of its operations, whether
/// a coding of that size and time is refused, and what notes that it stopped there): both only
/// grow as it codes.
#[derive(Clone, Copy)]
struct Limits<'s> {
    size: usize,
    time: Option<(Work, Refusal<'s>)>,
}

/// Whether a coding of a size and modelled decoding time is refused, and what notes that one
/// stopped for it.
pub(super) type Refusal<'s> = (&'s dyn Fn(usize, u64) -> bool, &'s core::cell::Cell<bool>);

impl Limits<'_> {
    const fn size(size: usize) -> Self {
        Self { size, time: None }
    }

    /// Whether a coding of `bytes` so far, with approximate copies of `approx`, is past them.
    fn passed(&self, bytes: usize, approx: Option<&crate::approx::Approx>) -> bool {
        if bytes > self.size {
            return true;
        }
        let Some((work, (refused, stopped))) = self.time else { return false };
        let past = refused(bytes, Work { approx: approx.map(|a| a.work).unwrap_or_default(), ..work }.cost(bytes));
        stopped.set(stopped.get() || past);
        past
    }
}

/// An approximate coding and what it costs to decode.
pub(super) struct Approximate {
    pub(super) coded: Vec<u8>,
    pub(super) work: Work,
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // encoder: the literals of one stream, held, and a header
fn write_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: &[u8],
    mode: LiteralMode,
    cursor: usize,
    limit: Limits<'_>,
    models: InlineModels,
) -> Option<(Vec<u8>, crate::approx::Work)> {
    let mut out = Vec::with_capacity(16 + literals.len());
    crate::write_varint(
        &mut out,
        ((literals.len() as u64 + if mode.inline() { models.bits() } else { 0 })
            << crate::codec::MODE_BITS)
            | mode as u64,
    );
    crate::rans::encode(literals, &mut out);
    let start = out.len();
    let mut enc = Encoder::new(out);
    if mode.inline() {
        return write_inline(
            base,
            new,
            ops,
            cursor,
            enc,
            approx_model(mode).map(|a| a.predicting(models.predicted)),
            limit,
            models,
        );
    }
    let mut model = model();
    model.exact_targets(mode != LiteralMode::Raw);
    let mut approx = approx_model(mode).map(|a| a.predicting(models.predicted));
    model.predict_lengths(approx.is_none());
    let mut st = State::at(cursor);
    let (mut run, mut checked) = (0, 0u32);
    let mut i = 0;
    for &(src, len) in ops {
        match src {
            None => run += len,
            Some(src) => {
                model.encode_literal_run(&mut enc, &mut st, run);
                run = 0;
                let offset = st.base_offset(src);
                model.encode_copy_body(&mut enc, &mut st, (src, len), (base, &new[..i]));
                if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                    approx.encode(&mut enc, base, offset, &new[i..i + len], i);
                }
                checked += 1;
                if enc.len() > limit.size || (checked.is_multiple_of(32) && limit.passed(enc.len(), approx.as_ref())) {
                    give(&mut model);
                    give_approx(approx);
                    return None;
                }
            }
        }
        i += len;
    }
    if run > 0 {
        model.encode_literal_run(&mut enc, &mut st, run);
    }
    give(&mut model);
    let work = approx.as_ref().map(crate::approx::Approx::encoder_work).unwrap_or_default();
    give_approx(approx);
    Some((enc.finish(start), work))
}
