//! What rebuilding a stream costs to decode, and whether expanding it pays for that.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Percent of level 1's inner delta that level 2's is assumed to reach at least (see
/// [`encode`]): 288 container pairs at level 2 had 0.178-1.0 of it (median 0.957); 15 kept
/// every pair the container won and skipped 74% of the expanded data's coding.
const INNER_FLOOR_PERCENT: usize = 15;

/// The container layer's own decoding work beyond its inner delta's, in thousandths of a
/// nanosecond (as [`crate::segment_work`], cycles at 4.5 a nanosecond), for level 3's price
/// ([`crate::container_price`]) and its inner delta's cap: a decode, a stream rebuilt, a byte
/// that rebuilds it (settings, corrections, exceptions), a packed byte of the base's streams
/// inflated and a byte of new data. Fitted with the rebuild costs below to one-thread decoding
/// cycles of 701 container deltas of the tuning sets (office documents, PDFs, PNG images,
/// notebooks, jars, APKs, archives at levels 2 and 3) together with the other binary kinds, each
/// kind weighted alike, out of fold by file (LOG 2026-11-07 "deflate chain steps", "steps by
/// level"): mean |log| error over container deltas 0.296 -> 0.209 with the steps, 0.161 with
/// their costs by zlib's level and by settings or following; archives' predicted/measured 0.43
/// -> 0.73 -> 0.99, APKs' 0.37 -> 0.61 -> 0.94, a 16 MB PNG symbol sheet's 1.27 -> 1.01.
const DECODE_WORK: u64 = 60_720_705;
const PIECE_WORK: u64 = 31_069_531;
const FIX_WORK: u64 = 2_655_613;
pub(super) const PACKED_WORK: u64 = 7_563;
const OUT_WORK: u64 = 357;
/// A stream deflated again by zlib's settings ([`Kind::Zlib`], [`Kind::ZlibPng`]) or following
/// a base stream's tokens ([`Kind::ZlibFollowed`]), where the match candidates deflating tries
/// are counted (hash chain steps, as the encoder counts them checking the rebuild:
/// [`ndelta_deflate::zlib::find_recipe_counted`], `follow_tokens`): a stream at zlib's levels
/// 1-6 and 7-9, a plain byte (zlib's more for each of its first [`WARM_BYTES`]: its window and
/// tables filling) and a step at those levels. Fitted to library decodes (in process, one
/// thread, fresh buffers) of 894 container deltas of the tuning sets (jars, APKs, office
/// documents, PDFs, tar.gz files and zips of tars, images), each stream rebuilt both ways
/// (lib round 25: 15,584 streams), on each decode's summed rebuild time, each family weighted
/// alike; out of fold by family the summed time's error was within main's on APKs and below it
/// on jars (0.17 against 0.24 mean |log|), office (0.20, 0.27) and PDFs (0.37, 0.40).
/// Following costs more a byte (taking the base's tokens, its parse's records) and a step (its
/// parse starts afresh after them): it is taken only where faster ([`deflate_rebuild`]).
const ZLIB_PIECE_WORK: [u64; 2] = [29_813_098, 105_772_378];
const ZLIB_BYTE_WORK: u64 = 1_550;
const ZLIB_WARM_WORK: u64 = 2_836;
const WARM_BYTES: usize = 1 << 15;
pub(super) const FOLLOW_PIECE_WORK: [u64; 2] = [69_393_206, 309_383_922];
pub(super) const FOLLOW_BYTE_WORK: u64 = 3_849;
const STEP_WORK: [[u64; 2]; 2] = [[2_319, 967], [4_821, 1_355]];
/// From corrections, per plain byte.
const CORRECTED_WORK: u64 = 1_553;
/// Per plain byte deflated again where the steps are not counted (streams too large to check
/// in memory, [`direct_recipe`], and before a stream is analysed), as fitted without them to
/// the same library decodes (lib round 25; was 3,270 and 11,490 from CLI decodes); xz frames,
/// not measured, as zlib's slow levels.
const ZLIB_WORK: [u64; 2] = [2_642, 15_239];
/// Per plain byte of a zstd frame compressed again, at the tool's default levels (up to
/// `ZSTD_FAST_LEVELS`) and its high ones: 2.8 ns (median of 31 frames of zstd -3 from a pipe of
/// 1-16 MB text tuning files, user and kernel time of one-thread level 2 decodes, the rest
/// modelled; was taken as zlib's slow levels, 11.5, which modelled those containers' decodes
/// at 2.6x their time) and 172 ns (15 package frames of levels 19 and 20 rebuilt in library
/// decodes at level 6, lib round 25; was 472 from the zstd tool's own time).
const ZSTD_WORK: [u64; 2] = [2_800, 171_621];
const ZSTD_FAST_LEVELS: u8 = 4;
const FOLLOW_WORK: [u64; 2] = [2_600, 5_070];

/// How a stream's deflate is rebuilt, for its modelled time: zlib's level and the match
/// candidates deflating tries, where counted.
pub(super) type Deflating = (u8, Option<u64>);

/// The decoder's work (thousandths of a nanosecond, [`DECODE_WORK`]) rebuilding a stream of
/// kind `kind` deflated as `deflating` says from `plain` bytes and `these` bytes.
pub(super) fn rebuild_time(kind: Kind, (level, steps): Deflating, plain: usize, these: usize) -> u64 {
    let slow = usize::from(level > 6);
    let deflating = match (kind, steps) {
        (Kind::Zlib | Kind::ZlibPng, Some(steps)) => {
            return ZLIB_PIECE_WORK[slow] + ZLIB_BYTE_WORK * plain as u64 + ZLIB_WARM_WORK * plain.min(WARM_BYTES) as u64 + STEP_WORK[0][slow].saturating_mul(steps);
        }
        (Kind::ZlibFollowed, Some(steps)) => return FOLLOW_PIECE_WORK[slow] + FOLLOW_BYTE_WORK * plain as u64 + STEP_WORK[1][slow].saturating_mul(steps),
        (Kind::Zlib | Kind::ZlibPng, None) => ZLIB_WORK[slow] * plain as u64,
        (Kind::ZlibFollowed, None) => FOLLOW_WORK[slow] * plain as u64,
        _ if kind.corrected() => CORRECTED_WORK * plain as u64,
        (Kind::Zstd, _) => ZSTD_WORK[usize::from(level > ZSTD_FAST_LEVELS)] * plain as u64,
        _ => ZLIB_WORK[1] * plain as u64,
    };
    PIECE_WORK + FIX_WORK * these as u64 + deflating
}

/// About what rebuilding stream `s` (compressed as `raw`) takes before it is analysed: deflating
/// it again at zlib's per-byte cost for the level its header names ([`ZLIB_WORK`]; a PNG's zlib
/// header, else the default levels' cost).
fn likely_rebuild_time(s: &Stream, raw: &[u8]) -> u64 {
    let header = if s.kind.png() { idat_chunks(raw, 4).and_then(|(_, _, zlib)| zlib.get(1).copied()) } else { None };
    // FLEVEL 3: zlib's levels 7-9.
    let slow = usize::from(header.is_some_and(|flg| flg >> 6 == 3));
    PIECE_WORK + ZLIB_WORK[slow] * s.plain.len() as u64
}

/// The layer's own decoding work (thousandths of a nanosecond, [`DECODE_WORK`]) for base streams
/// of `packed` bytes, `new_len` bytes of new data and streams rebuilt in `works` (their modelled
/// times). Its inner delta's codings are capped with it (a jar's lost its approximate
/// copies at 4.1x the modelled cycles of the coding without them, 1.14x for the whole decode:
/// 5,059 bytes came to 7,998).
pub(super) fn layer_work(packed: usize, new_len: usize, works: &[u64]) -> u64 {
    DECODE_WORK + PACKED_WORK * packed as u64 + OUT_WORK * new_len as u64 + works.iter().sum::<u64>()
}

/// The kernel's share of the layer's decoding work (thousandths of a nanosecond, as
/// [`layer_work`]): the fresh memory of the base's streams expanded and of the new ones' plain
/// text (at `plains` in the body), and a decode's own. Fitted to the kernel cycles of 1,040
/// one-thread decodes of the 261 container tuning pairs at levels 2 and 3 with and without the
/// layer, with lib round 17's cost per output byte and a start of each decode that the model
/// leaves out (the process's, about 2 M cycles, which library decodes do not pay): out of fold,
/// container decodes' kernel time predicted 0.86x of measured (median), was 0.06x.
pub(super) fn layer_kernel_work(base_streams: &[Stream], plains: &[core::ops::Range<usize>]) -> u64 {
    let base_plain: usize = base_streams.iter().map(|s| s.plain.len()).sum();
    let new_plain: usize = plains.iter().map(core::ops::Range::len).sum();
    KERNEL_LAYER_WORK + KERNEL_BASE_PLAIN_WORK * base_plain as u64 + KERNEL_NEW_PLAIN_WORK * new_plain as u64
}

/// See [`layer_kernel_work`]: 1.88 M cycles, 1.15 a base plain byte, 0.54 a new one (at 4.5 a
/// nanosecond).
const KERNEL_LAYER_WORK: u64 = 418_539_556;
pub(super) const KERNEL_BASE_PLAIN_WORK: u64 = 255;
const KERNEL_NEW_PLAIN_WORK: u64 = 121;

/// Whether level 2 charges PNG image stream `s` in `new` its compressed size or more for its
/// rebuild ([`crate::rebuild_charge`], its likely time, [`likely_rebuild_time`]) on a delta of
/// the plain one's size (`budget`): then it cannot pay even if its delta came to nothing, and is
/// not expanded (a 382 KB PNG of 5.6 MB pixels took the corrections predictor 8.4 s, and then
/// lost; 1 of 98 tuning PNG images pays even at level 3). Other streams are weighed with the
/// container ([`cannot_pay`]): text ones make container deltas far smaller than the plain one,
/// so charged as if of its size, jars and APKs lost every stream at price 1, a tar.gz its
/// 6,259x smaller delta, a zstd frame its 1 KB one.
fn png_cannot_pay(s: &Stream, new: &[u8], budget: Option<(usize, u64)>) -> bool {
    let raw = &new[s.start..s.start + s.len];
    s.kind.png() && budget.is_some_and(|(len, plain_time)| crate::rebuild_charge(len, likely_rebuild_time(s, raw) / 1000, plain_time) >= raw.len())
}

/// Where level 2 weighs a container against its plain delta (`budget`): the changed streams
/// but PNG images that cannot pay ([`png_cannot_pay`]), and the container's least size (the
/// larger of [`least_inner`] and [`residual`]); `Err` where none are left or it cannot pay with its least decoding
/// time before its streams are analysed ([`least_layer_work`]), so that they are not.
pub(super) fn weigh_early(budget: Option<(usize, u64)>, base: (&[u8], &[Stream]), (new, found, changed): (&[u8], &[Stream], Vec<usize>), options: Options) -> Result<(Vec<usize>, Option<usize>), ()> {
    let Some(budget) = budget else { return Ok((changed, None)) };
    // Streams no setting can rebuild here (zstd frames of the tool's high levels below level 6)
    // are not expanded: they are left out before their level 1 deltas are made.
    let changed: Vec<usize> = changed
        .into_iter()
        .filter(|&k| {
            let s = &found[k];
            !png_cannot_pay(s, new, Some(budget)) && (s.kind != Kind::Zstd || zstd_levels(&new[s.start..s.start + s.len], options.zstd_high).is_some())
        })
        .collect();
    if changed.is_empty() {
        return Err(());
    }
    let least = least_inner(base, (new, found, &changed), options).ok_or(())?.max(residual(budget.0, found, &changed));
    if cannot_pay(least, least_layer_work((base.1, found, &changed), new.len()), budget, new.len()) {
        return Err(());
    }
    Ok((changed, Some(least)))
}

/// Level 2's bound from below on a container delta from the plain one (`plain` bytes), before
/// the streams are analysed: expanding the `changed` streams of `found` replaces only their
/// compressed bytes by their plain text; every other byte of the new data is the same in the
/// inner delta as in the plain one, and the expanded base holds the raw base too, so the
/// container can save at most what the plain delta spends on those streams, at most about their
/// compressed length (sent as they are). Checked on every coded pass of the 228 guarded container
/// tuning pairs with one (350 passes): none below it, the least 0.7% of the plain delta above
/// (hist round 45). Research (`NDT_RESIDUAL=0`): not used.
fn residual(plain: usize, found: &[Stream], changed: &[usize]) -> usize {
    if crate::tune::get("RESIDUAL", 1) == 0 {
        return 0;
    }
    plain.saturating_sub(changed.iter().map(|&k| found[k].len).sum())
}

/// Level 2's bound from below on a container's inner delta, before its streams are analysed:
/// level 1's deltas of the changed streams (`changed` of `found`) against their counterparts in
/// the base, of which no level 2 inner delta was under 0.178 (288 container pairs, level 1's
/// delta of all the expanded data; `INNER_FLOOR_PERCENT`). Stream by stream, so that nothing
/// is copied (a whole expanded copy took an arXiv paper's PDF from 0.96 GB to 1.5 GB), and
/// large streams by a sample ([`LEAST_SAMPLE`]). Made once
/// for both of [`cannot_pay`]'s checks.
fn least_inner((base, base_streams): (&[u8], &[Stream]), (new, found, changed): (&[u8], &[Stream], &[usize]), options: Options) -> Option<usize> {
    let quick = Options { level: 1, ..options.containers(false) };
    let others = counterparts((base, base_streams), (new, found), changed, true);
    let sample = |len: usize| len.min(LEAST_SAMPLE);
    // Many small streams of one large counterpart coded it each (C26, sweep W119): past what is
    // fair, level 2 does not weigh the container (it is not coded).
    if !fair(changed.iter().zip(&others).map(|(&k, other)| (sample(found[k].plain.len()), other.map_or(0, |b| sample(base_streams[b].plain.len())))), base_streams) {
        return None;
    }
    let deltas = changed
        .iter()
        .zip(others)
        .map(|(&k, other)| {
            let s = &found[k];
            let other = other.map_or(&[][..], |k| &base_streams[k].plain[..]);
            // Larger streams by their first `LEAST_SAMPLE` bytes, scaled to their length.
            let (from, to) = (&other[..other.len().min(LEAST_SAMPLE)], &s.plain[..s.plain.len().min(LEAST_SAMPLE)]);
            let delta = crate::encode_one(from, to, quick).len();
            (delta as u64).saturating_mul(s.plain.len() as u64) / to.len().max(1) as u64
        })
        .fold(0u64, u64::saturating_add);
    Some(inner_floor(deltas))
}

/// [`INNER_FLOOR_PERCENT`] percent of `deltas`, saturating to `usize::MAX` (32-bit targets
/// overflowed `usize * 15` above 286 MiB; council round 19, Astra A5).
const fn inner_floor(deltas: u64) -> usize {
    let scaled = deltas.saturating_mul(INNER_FLOOR_PERCENT as u64) / 100;
    #[allow(clippy::cast_possible_truncation)] // clamped to `usize::MAX` right above
    if scaled > usize::MAX as u64 { usize::MAX } else { scaled as usize }
}

/// Whether coding streams against their counterparts (`pairs`: the plain bytes of each and of
/// its counterpart) codes counterparts' bytes at most four times the streams' and the base's
/// plain text, and 64 MiB: real containers' counterparts are about their streams' size.
pub(super) fn fair(pairs: impl Iterator<Item = (usize, usize)>, base_streams: &[Stream]) -> bool {
    let (own, others) = pairs.fold((0usize, 0usize), |(a, b), (own, other)| (a.saturating_add(own), b.saturating_add(other)));
    let base_plain = base_streams.iter().fold(0usize, |n, s| n.saturating_add(s.plain.len()));
    others <= own.saturating_add(base_plain).saturating_mul(4).saturating_add(64 << 20)
}

/// The most of a stream's plain text (and of its counterpart's) [`least_inner`] codes: the
/// memory of a 16 MiB level 1 delta, where a tar.gz's 161 MB stream took its level 2 encode
/// from 1.0 GB to 1.7 GB.
const LEAST_SAMPLE: usize = 16 << 20;

/// The least of the layer's decoding work (thousandths of a nanosecond, [`layer_work`] and
/// [`layer_kernel_work`]) before the streams are analysed: each changed stream rebuilt at the
/// least a stream and the least a byte any rebuild costs ([`rebuild_time`]).
fn least_layer_work((base_streams, found, changed): (&[Stream], &[Stream], &[usize]), new_len: usize) -> u64 {
    let rebuilt: Vec<u64> = changed.iter().map(|&k| LEAST_PIECE_WORK + LEAST_BYTE_WORK * found[k].plain.len() as u64).collect();
    let plains: Vec<core::ops::Range<usize>> = changed.iter().map(|&k| 0..found[k].plain.len()).collect();
    layer_work(base_streams.iter().map(|s| s.len).sum(), new_len, &rebuilt) + layer_kernel_work(base_streams, &plains)
}

/// The least of [`rebuild_time`]'s costs a stream and a plain byte, over every way to rebuild.
const LEAST_PIECE_WORK: u64 = min_of(&[PIECE_WORK, ZLIB_PIECE_WORK[0], ZLIB_PIECE_WORK[1], FOLLOW_PIECE_WORK[0], FOLLOW_PIECE_WORK[1]]);
const LEAST_BYTE_WORK: u64 = min_of(&[ZLIB_BYTE_WORK, FOLLOW_BYTE_WORK, CORRECTED_WORK, ZLIB_WORK[0], ZLIB_WORK[1], ZSTD_WORK[0], ZSTD_WORK[1], FOLLOW_WORK[0], FOLLOW_WORK[1]]);

const fn min_of(values: &[u64]) -> u64 {
    let (mut least, mut k) = (u64::MAX, 0);
    while k < values.len() {
        if values[k] < least {
            least = values[k];
        }
        k += 1;
    }
    least
}

/// Whether level 2 would refuse a container whose inner delta is `least` bytes at least and whose
/// layer takes `layer` at least to decode, against `budget` (the plain delta and its decoding
/// time): where its size and its charge for decoding more slowly ([`crate::rebuild_charge`])
/// already reach the plain delta, it is not analysed (`layer` the least before) or not coded.
/// Research (`NDT_BEYOND=0`): weighed only once coded (the 261 container tuning pairs: no delta
/// changes, PDFs' encode 2.3x).
pub(super) fn cannot_pay(least: usize, layer: u64, (budget, plain_time): (usize, u64), new_len: usize) -> bool {
    if crate::tune::get("BEYOND", 1) == 0 {
        return false;
    }
    // Its inner delta decodes in about the plain one's time: the layer's is the difference.
    let floor = least.saturating_add(crate::rebuild_charge(least, layer / 1000, plain_time));
    floor >= budget && floor.saturating_mul(crate::CONTAINER_SURE) > new_len
}

/// What rebuilds new stream `s` from its plain text (as [`corrections`]), if it is worth
/// expanding: large corrections can cost more than they save, and then the stream stays
/// compressed (looked at early, from an estimate, and again).
pub(super) fn analyse(s: &Stream, (base, base_streams, other): (&[u8], &[Stream], Option<usize>), new: &[u8], (options, budget, fair): (Options, Option<(usize, u64)>, bool), threads: usize) -> Option<(Kind, Vec<u8>, u64)> {
    let raw = &new[s.start..s.start + s.len];
    let _phase = crate::phases::enter("analyse", crate::phases::key(&[raw], &[s.start as u64]));
    // A PNG image's rebuild is charged again with its time once known ([`png_cannot_pay`]).
    let budget = budget.filter(|_| options.tuned().level == 2 && s.kind.png());
    let charged = |time: u64| budget.is_some_and(|(len, plain_time)| crate::rebuild_charge(len, time / 1000, plain_time) >= raw.len());
    let sizes = core::cell::OnceCell::new();
    // Corrections only where the receiver can apply them (`Options::corrections`).
    let pays = |corrections: usize| {
        options.corrections_ok()
            && (crate::times(corrections, DOUBTFUL_SHARE) <= raw.len() as u64 || fair && {
                let (plain, compressed) = *sizes.get_or_init(|| expansion_sizes(options, base, other.map(|k| &base_streams[k]), s, raw));
                plain + corrections < compressed
            })
    };
    let slow = options.zstd_high;
    let follow = match options.tuned().level {
        2..=4 => Follow::Any,
        _ => Follow::Exact,
    };
    let (kind, data, time) = corrections(s, raw, other.map(|k| (k, base, &base_streams[k])), (threads, slow, follow, &charged, options.lim()), &pays)?;
    (!charged(time) && (!kind.corrected() || pays(data.len()))).then_some((kind, data, time))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `inner_floor` scales in `u64` and saturates to `usize::MAX` without overflowing 32-bit
    /// `usize * 15` above 286 MiB (council r19, Astra A5).
    #[test]
    fn inner_floor_does_not_overflow_above_286_mib() {
        assert_eq!(inner_floor(0), 0);
        assert_eq!(inner_floor(1000), 150);
        assert_eq!(inner_floor(360 << 20), 54 << 20);
        let max_expected = usize::try_from(u64::MAX / 100).unwrap_or(usize::MAX);
        assert_eq!(inner_floor(u64::MAX), max_expected);
    }

    /// `cannot_pay` saturates when `rebuild_charge` reaches `usize::MAX` on 32-bit targets rather
    /// than overflowing `least + rebuild_charge(...)` (council r20, Astra F2).
    #[test]
    fn cannot_pay_saturates_rebuild_charge_overflow() {
        assert!(cannot_pay(90 << 20, 1_120_000_000_000, (8, 15_000_000), 16_797_578));
    }
}
