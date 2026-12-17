//! The encoder around the core delta: which layers wrap it (containers, fonts, base64, filters,
//! code signatures, call sites, a zstd frame after the base), each priced against the plain
//! delta, and the chain of levels a level tries.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Level 2's charge on a container delta of `len` bytes decoding `extra` nanoseconds more slowly
/// than the plain delta (`plain_time`, [`decode_time`]) at the level's price
/// ([`container_price`]): what its slower decoding costs ([`slowdown_charge`]), for streams
/// and containers that cannot pay before they are coded ([`container::encode`]).
#[cfg(feature = "containers")]
pub(crate) fn rebuild_charge(len: usize, extra: u64, plain_time: u64) -> usize {
    container_price(2).map_or(0, |price| slowdown_charge(len, plain_time.saturating_add(extra), plain_time, price))
}

/// The modelled start of a decode, nanoseconds: the process and the container's
/// ([`encode::START_COST`], cycles at 4.5 a nanosecond as [`segment_work`]).
fn decode_start() -> u64 {
    encode::start_cost() / encode::COST_SCALE * 2 / 9
}

/// A delta's modelled decoding time from its work ([`delta_work`]): the start included.
pub(crate) fn decode_time(work: u64) -> u64 {
    decode_start() + work
}

/// The price levels 2 and 3 put on a container delta's slower decoding against the delta
/// without the layer, on modelled decoding times (the inner delta's, the kernel's for the
/// output and the layer's own work fitted, `container::DECODE_WORK`). Level 2: price 1, the
/// container kept where its size times its decoding time is the smaller (user's level decision,
/// 2026-11-01). Level 3: none, the smaller delta kept, as milestone 15 did and as levels 4-6 do
/// (user's decision 2026-11-10: never bigger beats a faster decode). With price 20, milestone 16
/// coded 54 of 154 tuning images and 39 of 66 PDFs at level 3 more than 25% larger than
/// milestone 15; kept wherever smaller they decode as milestone 15's did (0.7-0.9x its one-thread
/// first call), 6.6-15x milestone 16's in images, spreadsheets and PDFs. Research: `NDT_CPRICE`
/// (level 3's price, milestone 16's [`encode::SLOWDOWN_PRICE`]), `NDT_CPRICE2` (level 2; 0: the
/// smaller).
pub(crate) fn container_price(level: u8) -> Option<usize> {
    let price = match level {
        2 => tune::get("CPRICE2", LEVEL2_CONTAINER_PRICE),
        3 => tune::get("CPRICE", 0),
        _ => 0,
    };
    (price > 0).then_some(price)
}

/// See [`container_price`].
const LEVEL2_CONTAINER_PRICE: usize = 1;

/// The size [`container_price`]'s `price` charges a delta of `len` bytes decoding in `time`
/// against one decoding in `other` (both [`decode_time`]s): it is kept where its size and the
/// charge beat the other's, `len (1 + (s - 1) / price)` for a slowdown `s` (as the level's
/// other choices weigh time).
fn slowdown_charge(len: usize, time: u64, other: u64, price: usize) -> usize {
    let charge = len as u128 * u128::from(time.saturating_sub(other)) / (price as u128 * u128::from(other.max(1)));
    usize::try_from(charge).unwrap_or(usize::MAX)
}

/// The delta through the font layer, if `new` is a TrueType font and that is smaller.
#[cfg(feature = "fonts")]
fn with_fonts(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    // From level 3: the transform costs decoding time (about 70 MB/s each way).
    if !Options::layer(options.switch(SW_FONTS), options.tuned().level >= 3) {
        return None;
    }
    if !font::may_be_font(new) {
        return None;
    }
    let inner = options.fonts(false);
    // Both deltas at once: a font is one or two segments, so either alone leaves most threads
    // idle (Cascadia Code VTT sources, 1.1-1.6 MB: level 3 took 0.15-0.66 s, hdiffz 0.04-0.16).
    // Where the font does not transform, the plain delta is the one the caller would code.
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => font::encode(base, new, inner),
        _ => Some(encode_one(base, new, inner)),
    });
    let plain = both.pop().flatten()?;
    let Some(layered) = both.pop().flatten() else {
        return Some(plain);
    };
    // The layer rebuilds the whole font (about 4 ns per font byte), so below level 6 it is
    // kept, like one stream over segments, only where smaller by `1/JOIN_MARGIN`: near-ties
    // stay plain.
    let margin = if options.tuned().level < 6 {
        plain.len().checked_div(tune::get("FONTTIE", JOIN_MARGIN)).unwrap_or(0)
    } else {
        0
    };
    // Kept wherever smaller, as the containers are at level 3 (user's decision 2026-11-10: never
    // bigger beats a faster decode). The transforms take 5-33 cycles per byte of glyph data, so a
    // light edit of a 16 MB CJK font, 427 bytes through the layer, decodes in about 700 M cycles,
    // 667 bytes plain in 64 M; the level's 1.25x cap had made 19 of 82 tuning font pairs at level
    // 3 more than 25% bigger than at milestone 15 (worst 4.1x). Research: `NDT_FONTCAP=1` weighs
    // the layer within the level's cap (`Config::capped`) as before.
    let fast = tune::get("FONTCAP", 0) == 0
        || options.tuned().config().capped(8, true, font::delta_work(base, new, &layered), delta_work(&plain, base.len(), new.len()));
    Some(if layered.len() + margin < plain.len() && fast { layered } else { plain })
}

/// The base64 layer's delta, if `new` has enough base64 text and the layer makes the delta
/// smaller than the one without it.
#[cfg(feature = "base64")]
fn with_base64(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    if !Options::layer(options.switch(SW_BASE64), options.tuned().level >= 2) {
        return None;
    }
    let runs = base64::plan(base, new, options.lim().get(limits::at::BASE64_SHARE))?;
    let inner = options.base64(false);
    // Both deltas at once, as for fonts (notebooks took 3.25x the time with the layer).
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => base64::encode_planned(base, new, &runs, inner),
        _ => encode_one(base, new, inner),
    });
    let plain = both.pop()?;
    let layered = both.pop()?;
    Some(if layered.len() < plain.len() { layered } else { plain })
}

/// The stream encoder's delta of an archive [`Limits::archive_stream_from`] or larger (the
/// group codes the changed entry against its counterpart alone, where the whole-input parse
/// thins its index over all the others; smaller archives are not measured; `NDT_ARCHSTREAM`
/// sets the size) with a changed
/// entry it codes as a group, else `None`. Groups' own encodes (`big_streams`) never stream.
#[cfg(feature = "std")]
fn as_stream(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    let from = tune::get("ARCHSTREAM", options.lim().get(limits::at::ARCHIVE_STREAM_FROM));
    if new.len() < from.max(options.lim().min_streamed()) || options.big_streams || !stream::plans_groups(base, new, options) {
        return None;
    }
    let mut out = Vec::new();
    stream::encode_stream_in_memory(base, new, &mut out, options).ok()?;
    Some(out)
}

/// The delta of `new` against one earlier version.
pub(crate) fn encode_one(base: &[u8], new: &[u8], options: Options) -> Vec<u8> {
    let _phase = phases::enter("encode", 0);
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    #[cfg(feature = "std")]
    if let Some(delta) = as_stream(base, new, options) {
        return delta;
    }
    if let Some(signed) = Signed::of(base, new, options)
        && let Some(delta) = signed.encode(&mut new.to_vec(), options, |new| encode_inner(base, new, options.codesign(false)))
    {
        return delta;
    }
    encode_inner(base, new, options).0
}

/// [`encode_one`] after the code signature filter: with the call-site layer where it is smaller
/// ([`with_call_sites`]), with its modelled decoding time where known ([`Timed`]).
pub(crate) fn encode_inner(base: &[u8], new: &[u8], options: Options) -> Timed {
    let Some((below, options)) = level_below_own(options, new) else { return encode_inner_at(base, new, options) };
    let sides = [options, below];
    let deltas = parallel(2, options.job_threads(new.len(), &[options.level, below.level]), |k| encode_inner_at(base, new, sides[k]));
    own_or_below(deltas, (base.len(), options))
}

/// How level 6 weighs level 5's own delta ([`level_below_own`]): the flags of
/// [`Options::weighed`].
struct Weigh;

impl Weigh {
    /// A side of the weighing.
    const SIDE: u8 = 1;
    /// Level 6's own side codes only its own body and the default level's (the anchor of its
    /// cap, as in its chain), level 5's delta holding the other lower levels'.
    const OWN_ONLY: u8 = 2;
    /// Level 6's own body is level 5's parse in level 6's coding: no parse of its own.
    const NO_OWN_PARSE: u8 = 4;
    /// Research (`NDT_L6L5=2`): its own side without the default level's body.
    const NO_DEFAULT: u8 = 8;
}

/// The options of level 5 and of level 6 for weighing level 6's own delta against level 5's own
/// (the one `-5` writes) once, at the top (design decision 7 = B), if this encode does: level 6 of
/// text. Level 6's chain coded level 5 only as a fallback body in its own literal contexts, and
/// its layers chose in two stages, so level 5's own delta was never a candidate: level 6 was
/// larger than level 5 on 9 of 382 frontier pairs (consolidation C1). Its own side then codes
/// level 5's parse in its own coding, with the default level's body as the cap's anchor: level
/// 6's own parse won on few files for a third of its encode (core round 43). Binary data keeps
/// its chain (weighing it gained nothing: fonts encoded 1.15x, images 1.48x). Research (knobs):
/// `NDT_L6L5` 0 never weighs; 1 weighs beside level 6's whole chain; 2 its own body only; 3 as 2
/// with the default level's body; 4 the rule above (the default); `NDT_L6OWN=1` keeps level 6's
/// own parse.
fn level_below_own(options: Options, new: &[u8]) -> Option<(Options, Options)> {
    if options.tuned().level != Options::MAX_LEVEL || options.fallback || options.text || options.weighed != 0 {
        return None;
    }
    let (mode, own_parse) = match tune::get("L6L5", 4) {
        4 if encode::looks_textual(new) => (3, tune::get("L6OWN", 0) == 1),
        4 | 0 => return None,
        mode => (mode, tune::get("L6OWN", 1) == 1),
    };
    let flags = Weigh::SIDE | if mode >= 2 { Weigh::OWN_ONLY } else { 0 } | if own_parse { 0 } else { Weigh::NO_OWN_PARSE };
    let flags = flags | if mode == 2 { Weigh::NO_DEFAULT } else { 0 };
    let below = Options { level: 5, order2: false, zstd_high: false, word_parts: true, weighed: Weigh::SIDE, ..options.with_switch(SW_XZ_HIGH, options.xz_high_at(5)) };
    Some((below, Options { weighed: flags, ..options }))
}

/// Of level 6's own delta and level 5's own ([`level_below_own`]), the one level 6 keeps: where
/// both times are modelled, within its cap the smaller ([`encode::Config::chosen_body`]), level
/// 5's on ties; else the smaller.
fn own_or_below(deltas: Vec<Timed>, (base_len, options): (usize, Options)) -> Timed {
    let times: Option<Vec<(usize, u64)>> = deltas.iter().map(|(d, t)| t.map(|t| (d.len(), t))).collect();
    let chosen = times.as_ref().and_then(|times| options.tuned().config().chosen_body(times, base_len));
    #[cfg(ndelta_knobs)]
    if tune::get("WEIGHPRINT", 0) == 1 {
        let all: Vec<String> = deltas.iter().map(|(d, t)| alloc::format!("{}:{}", d.len(), t.map_or(-1, i128::from))).collect();
        std::eprintln!("NDTWEIGH {chosen:?} {}", all.join(","));
    }
    match chosen {
        Some(k) => deltas.into_iter().nth(k).unwrap_or_default(),
        None => deltas.into_iter().rev().reduce(|lower, d| if lower.0.len() <= d.0.len() { lower } else { d }).unwrap_or_default(),
    }
}

/// [`encode_inner`] at the options' own level.
fn encode_inner_at(base: &[u8], new: &[u8], options: Options) -> Timed {
    if let Some(plan) = call_sites(base, new, options) {
        let mut zeroed = new.to_vec();
        for &(s, e) in &plan.2 {
            zeroed[s..e].fill(0);
        }
        let inner = encode_rest(base, &zeroed, options.below_call_sites());
        drop(zeroed);
        return with_call_sites(plan, inner, options);
    }
    encode_rest(base, new, options)
}

/// The plan of the call-site layer ([`callsite::plan`]) for `base` and `new`, from the default
/// level on.
fn call_sites(base: &[u8], new: &[u8], options: Options) -> Option<callsite::Plan> {
    (Options::layer(options.switch(SW_CALL_SITES), options.tuned().level >= DEFAULT_LEVEL) && tune::get("CALLSITES", 1) == 1)
        .then(|| callsite::plan(base, new))
        .flatten()
}

/// The call-site layer's delta ([`callsite::CALL_SITES`]): its header from `plan`, the taken
/// records' rows coded against the base's, then `inner` (the delta of the new data with their
/// tables zeroed). Taken wherever planned (unchanged tables never are), at every level: a second
/// encode without the layer, kept where smaller, gave the same delta on all but a few pairs for
/// twice the encode of the programs that have the tables (level 3: +0.42% on 1 of 40 ELF pairs,
/// duckdb x64; level 4: 1 of 41, +0.5%, exec round 74; level 5: 1 of 47, +0.53%, exec round 75;
/// level 6: 2 of 85, worst +0.75%, helix Mach-O ARM64, consolidation E1).
#[allow(clippy::disallowed_methods)] // encoder: a layer's header (a few bytes, or tables smaller than the data held) and the inner delta held
fn with_call_sites((base_rows, side, _): callsite::Plan, (inner, inner_time): Timed, options: Options) -> Timed {
    // Above the default level at least level 5: the rows are a few percent of the delta and of
    // its decoding time (40 Rust/C++ pairs at level 3: -0.5% median for +0.1% decode
    // instructions, but +14% encode, which the default level does not pay).
    let own = options.tuned().level;
    let level = if own <= DEFAULT_LEVEL { own } else { own.max(5) };
    let level = u8::try_from(tune::get("CSLEVEL", usize::from(level))).unwrap_or(level);
    let (rows, rows_time) = encode_at_least_as_small_timed(&base_rows, &side, Options { level, ..options.tuned() });
    let mut delta = vec![filter::FILTER_BYTE];
    write_varint(&mut delta, callsite::CALL_SITES);
    write_varint(&mut delta, rows.len() as u64);
    delta.extend_from_slice(&rows);
    delta.extend_from_slice(&inner);
    let time = inner_time.zip(rows_time).map(|(a, b)| a + b);
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        std::eprintln!("NDTCS {} {} {}", side.len(), rows.len(), delta.len());
    }
    (delta, time)
}

/// A delta and its modelled decoding time (cycles beyond the start, as
/// [`encode_at_least_as_small_timed`]'s) where known.
type Timed = (Vec<u8>, Option<u64>);

/// Whether a delta with a layer or filter (`layered`: its size and modelled decoding time) is
/// kept over the same without it (`plain`): where both times are modelled and the level caps
/// decoding time, the smaller within the cap of the faster ([`encode::Config::chosen_body`], as
/// the level's bodies), `plain` on ties; else `None`, the layer's own size rule. Research:
/// `NDT_LAYERCAP=0` always `None`.
fn takes_layer(layered: (usize, Option<u64>), plain: (usize, Option<u64>), (base_len, options): (usize, Options)) -> Option<bool> {
    let (Some(lt), Some(pt)) = (layered.1, plain.1) else { return None };
    if tune::get("LAYERCAP", 1) == 0 {
        return None;
    }
    options.tuned().config().chosen_body(&[(layered.0, lt), (plain.0, pt)], base_len).map(|k| k == 0)
}

/// [`encode_inner`] without the call-site layer.
fn encode_rest(base: &[u8], new: &[u8], options: Options) -> Timed {
    #[cfg(feature = "fonts")]
    if let Some(delta) = with_fonts(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "base64")]
    if let Some(delta) = with_base64(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "words")]
    if let Some(delta) = words::with_words(base, new, options) {
        // Its modelled time only to the weighing of level 6 against level 5 (C1 research).
        return if options.weighed != 0 { delta } else { (delta.0, None) };
    }
    match unfiltered(base, new, options) {
        Unfiltered::Done(delta) => delta,
        Unfiltered::Filter(choice, delta, priced) => filtered_delta((delta, priced), choice, base, new, options),
    }
}

/// The delta through filter `choice` ([`with_filtered`]), or the plain one where its tables cannot
/// be held (32-bit targets) or it is not apart ([`filter::Choice::filtered`]).
fn filtered_delta(delta: (Timed, Option<(u64, usize)>), choice: filter::Choice, base: &[u8], new: &[u8], options: Options) -> Timed {
    choice.filtered(base, 0).and_then(|b| Some((b, choice.filtered(new, 1)?))).map_or_else(
        || plain_delta(base, new, options),
        |(base, new)| with_filtered(delta, choice, encode_at_least_as_small_timed(&base, &new, options.tuned()), (base.len(), new.len(), options)),
    )
}

/// [`encode_with_mut`] without the check value (a layer's inner delta).
pub(crate) fn encode_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Vec<u8> {
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    #[cfg(feature = "std")]
    if let Some(delta) = as_stream(base, new, options) {
        return delta;
    }
    if let Some(signed) = Signed::of(base, new, options)
        && let Some(delta) = signed.encode(new, options, |new| encode_inner_mut(base, new, options.codesign(false)))
    {
        return delta;
    }
    encode_inner_mut(base, new, options).0
}

/// [`encode_with_mut`] after the code signature filter, as [`encode_inner`] (the taken tables
/// zeroed in place, and restored).
fn encode_inner_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    let Some((below, options)) = level_below_own(options, new) else { return encode_inner_mut_at(base, new, options) };
    let deltas = vec![encode_inner_mut_at(base, new, options), encode_inner_mut_at(base, new, below)];
    own_or_below(deltas, (base.len(), options))
}

/// [`encode_inner_mut`] at the options' own level.
fn encode_inner_mut_at(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    if let Some(plan) = call_sites(base, new, options) {
        let kept: Vec<Vec<u8>> = plan.2.iter().map(|&(s, e)| new[s..e].to_vec()).collect();
        for &(s, e) in &plan.2 {
            new[s..e].fill(0);
        }
        let mut zeroed = InPlace::new(&mut *new, |new| {
            for (&(s, e), kept) in plan.2.iter().zip(&kept) {
                new[s..e].copy_from_slice(kept);
            }
        });
        let inner = encode_rest_mut(base, &mut zeroed, options.below_call_sites());
        drop(zeroed);
        return with_call_sites(plan, inner, options);
    }
    encode_rest_mut(base, new, options)
}

/// [`encode_inner_mut`] without the call-site layer.
fn encode_rest_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    #[cfg(feature = "fonts")]
    if let Some(delta) = with_fonts(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "base64")]
    if let Some(delta) = with_base64(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "words")]
    if let Some(delta) = words::with_words(base, new, options) {
        // Its modelled time only to the weighing of level 6 against level 5 (C1 research).
        return if options.weighed != 0 { delta } else { (delta.0, None) };
    }
    match unfiltered(base, new, options) {
        Unfiltered::Done(delta) => delta,
        // Where the filter holds on both sides (after pre-unwind passes): it is applied in place;
        // otherwise pre passes and any already-filtered side are rolled back and we fall back to
        // the plain delta, as [`filtered_delta`] does.
        Unfiltered::Filter(choice, delta, priced) if filter::in_place(choice.filter) => {
            let lens = (base.len(), new.len(), options);
            if choice.filter_in_place(base, 0) {
                let base_filtered = InPlace::new(&mut *base, |base| choice.apply_held(base, 0, false));
                if choice.filter_in_place(new, 1) {
                    let new_filtered = InPlace::new(&mut *new, |new| choice.apply_held(new, 1, false));
                    let inner = encode_at_least_as_small_timed(&base_filtered, &new_filtered, options.tuned());
                    drop((new_filtered, base_filtered));
                    return with_filtered((delta, priced), choice, inner, lens);
                }
                drop(base_filtered);
            }
            plain_delta(base, new, options)
        }
        Unfiltered::Filter(choice, delta, priced) => filtered_delta((delta, priced), choice, base, new, options),
    }
}

/// The code signatures of a new version whose page hashes the decoder may compute
/// ([`codesign`]): their tables, verified, and the slot bytes not among the base's hashes.
pub(crate) struct Signed {
    tables: Vec<codesign::Table>,
    saved: usize,
    base_len: usize,
    /// The decoder's hashing as priced ([`codesign::hash_work`]).
    hashing: u64,
}

impl Signed {
    /// `new`'s signatures, where the level recomputes them ([`Signed::price`]) and they would
    /// save more than they take to describe.
    fn of(base: &[u8], new: &[u8], options: Options) -> Option<Self> {
        Self::price(options.tuned().level, options.switch(SW_CODESIGN))?;
        let tables = codesign::tables(new);
        if tables.is_empty() {
            return None;
        }
        let tables = codesign::verified(new, tables, options.thread_count());
        let saved = codesign::new_slot_bytes(base, new, &tables);
        let hashing = codesign::hash_work(new, &tables);
        (saved > SIGNED_MIN_SAVED).then_some(Self { tables, saved, base_len: base.len(), hashing })
    }

    /// How a level weighs the decoder's hashing time (about 12 cycles a byte of the image
    /// without SHA instructions, as much as decoding a level 3 delta of an executable takes,
    /// 5-10x levels 1-2's; 3.4 on ARM64 Macs, [`codesign::hash_work`]): not at
    /// all at levels 4-6 (`Some(0)`: size first, within the level's cap), at level 3 as its other choices
    /// ([`encode::SLOWDOWN_PRICE`]); levels 0-2 leave the hashes in the delta (`None`):
    /// under level 2's size times decode time rule they would have to be most of the delta.
    /// `NDT_CODESIGN` (research): 0 never, 2 at every level by size alone.
    /// [`Options::codesign`] as asked: `Some(false)` never, `Some(true)` by size alone where
    /// the level would not.
    pub(crate) fn price(level: u8, asked: Option<bool>) -> Option<u64> {
        match (tune::get("CODESIGN", 1), asked) {
            (0, _) | (_, Some(false)) => None,
            (2 | 3, _) => Some(0),
            _ => match level {
                0..=2 => asked.map(|_| 0),
                DEFAULT_LEVEL => Some(encode::SLOWDOWN_PRICE as u64),
                _ => Some(0),
            },
        }
    }

    /// The delta of `new` with the slots zeroed, coded by `encode` (`new` is as it was when
    /// this returns) and wrapped in filter 8, where its size with the hashing time priced as
    /// the level does beats that of the delta with the hashes (`saved` bytes larger, decoding
    /// as fast as the inner delta); else `None`. The inner delta's time is [`delta_work`]'s;
    /// research `NDT_SIGNTIME=1`: its modelled one where known (the caps' [`Timed`], cycles
    /// from the start). That model is the better one for the inner delta (filtered/plain decode
    /// ratios of 33 signed Mach-O tuning pairs at level 3: 1.052x measured against 1.087x,
    /// median), but against it [`codesign::HASH_WORK`], the rate x86-64 slices' hashing is priced
    /// at (SHA-256 without the SHA instructions), takes more of the time: at level 4 two x86-64
    /// slices then lost their filter over the cap (ruff, uv: +27%) where with SHA-NI they decode
    /// 1.03x as slowly as without it. Off until that rate is settled.
    #[allow(clippy::disallowed_methods)] // encoder: a layer's header (a few bytes, or tables smaller than the data held) and the inner delta held
    fn encode(self, new: &mut [u8], options: Options, encode: impl FnOnce(&mut [u8]) -> Timed) -> Option<Vec<u8>> {
        let price = Self::price(options.tuned().level, options.switch(SW_CODESIGN))?;
        let kept = codesign::zero(new, &self.tables);
        let mut zeroed = InPlace::new(&mut *new, |new| codesign::restore(new, &self.tables, &kept));
        let (inner, inner_time) = encode(&mut zeroed);
        drop(zeroed);
        let mut delta = vec![filter::FILTER_BYTE];
        write_varint(&mut delta, filter::MACHO_SIGNATURE);
        codesign::write(&self.tables, &mut delta);
        delta.extend_from_slice(&inner);
        // `size (1 + (s - 1) / price) < size + saved` for the slowdown `s` hashing adds.
        // The inner delta's time is known only once it is coded: a refused filter costs a
        // second encode (no bound on that time decides it before).
        let modelled = inner_time.filter(|_| tune::get("SIGNTIME", 0) == 1);
        let (time, hashing) = match modelled {
            // Cycles, at the 4.5 a nanosecond the hashing's rate is priced at.
            Some(t) => (u128::from(t + encode::decode_start(self.base_len)), u128::from(self.hashing) * 9 / 2),
            None => (u128::from(delta_work(&inner, self.base_len, new.len())), u128::from(self.hashing)),
        };
        let pays = (price == 0 || delta.len() as u128 * hashing < self.saved as u128 * u128::from(price) * time)
            && options.tuned().config().capped(7, true, u64::try_from(time + hashing).unwrap_or(u64::MAX), u64::try_from(time).unwrap_or(u64::MAX))
            || tune::get("CODESIGN", 1) == 3;
        #[cfg(ndelta_knobs)]
        if tune::get("LAYERPRINT", 0) == 1 {
            std::eprintln!("NDTSIGN {} {} {} {} {pays}", new.len(), delta.len(), time, hashing);
        }
        pays.then_some(delta)
    }
}

/// Signatures whose new hashes come to fewer bytes than this stay in the delta.
const SIGNED_MIN_SAVED: usize = 64;

/// What [`unfiltered`] leaves: the delta, or the filter to try and the delta so far (empty
/// if there is none to compare with; a container delta's modelled decoding time and the price
/// on it where the level has one, [`container_price`]).
enum Unfiltered {
    Done(Timed),
    Filter(filter::Choice, Timed, Option<(u64, usize)>),
}

/// The filtered delta (`inner`, coded by `choice` for the filtered base and new data of
/// `lens`) if smaller than `delta` (with the charge on its decoding time where priced,
/// [`slowdown_charge`]) or if that is empty, else `delta`; where both decoding times are
/// modelled (no container delta), as [`takes_layer`] weighs them.
#[allow(clippy::disallowed_methods)] // encoder: a layer's header (a few bytes, or tables smaller than the data held) and the inner delta held
fn with_filtered(((delta, delta_time), priced): (Timed, Option<(u64, usize)>), choice: filter::Choice, (inner, inner_time): Timed, (base_len, new_len, options): (usize, usize, Options)) -> Timed {
    let charge = priced.map_or(0, |(time, price)| slowdown_charge(delta.len(), time, decode_time(delta_work(&inner, base_len, new_len)), price));
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        std::eprintln!("NDTFILT {} {new_len} {} {} {charge}", choice.filter, delta.len(), inner.len());
    }
    let filtered = |inner: Vec<u8>| {
        let mut filtered = vec![filter::FILTER_BYTE];
        filter::write(choice, &mut filtered);
        filtered.extend_from_slice(&inner);
        filtered
    };
    let inner_time = inner_time.map(|t| t + filter_work(choice, new_len));
    if delta.is_empty() {
        return (filtered(inner), inner_time);
    }
    let takes = if priced.is_none() { takes_layer((inner.len() + 3, inner_time), (delta.len(), delta_time), (base_len, options)) } else { None };
    if takes.unwrap_or(inner.len() + 3 < delta.len().saturating_add(charge)) { (filtered(inner), inner_time) } else { (delta, delta_time) }
}

/// Modelled cycles of undoing `choice` on `new_len` bytes of decoded data, beyond the inner
/// delta's: [`ARM64_FILTER_WORK`] for the ARM64 code's rewriting (the ARM64 filter, or its bit
/// on the ELF table filters); the table filters' own passes are within the model's error
/// without a term (filters 11, 12, 16: 31 of 34, 60 of 64 and 9 of 10 tuning pairs'
/// filtered/plain decode ratios within 10% of measured).
fn filter_work(choice: filter::Choice, new_len: usize) -> u64 {
    if filter::table_filter(choice.filter) == filter::ARM64 || choice.filter & filter::ARM64_CODE != 0 {
        tune::get("F1WORK", ARM64_FILTER_WORK) as u64 * new_len as u64 / 10
    } else {
        0
    }
}

/// Tenths of a cycle per output byte the decoder takes to undo the ARM64 filter: fitted to the
/// filtered/plain library decode ratios of 17 level 4 tuning pairs (12 programs, Mach-O and ELF;
/// in process, one thread, least of 7): without it the model put the filtered delta at 0.935x
/// its measured ratio (median; 13 within 10%), with it 1.004 (16 within 10%, out of fold by
/// program; CLI decodes gave 4.9). Research: `NDT_F1WORK`.
const ARM64_FILTER_WORK: usize = 41;

/// Tenths of a cycle per base byte the decoding of a DEX delta with remapped offsets takes beyond
/// its inner delta's modelled time (remapping the base): the inner codings' cap counts it on
/// both sides ([`Options::outer_work`]). Measured on 15 tuning DEX files (9 programs, levels 1-5,
/// one thread, min of 7 interleaved, task-clock): 5.5-7.7 cycles a base byte by level, median 6;
/// on library decodes (in process) the ratios between their codings fit as well from 4 to 7.
/// Without it, a level 4 coding 41% smaller was refused at a modelled 1.64x of the fastest
/// (antennapod classes3: measured 1.11x).
const DEX_LAYER_WORK: u64 = 60;

/// The filter [`unfiltered`] tries at `options`' level ([`filter::choice`]), with level 4's rules
/// and Go's function table above the default level.
fn filter_choice(base: &[u8], new: &[u8], options: Options) -> Option<filter::Choice> {
    let choice = filter::choice(base, new, options.tuned().level, options.jvm_maps())
        // Level 4 (level 5's parse once) is for faster encodes: not the ARM64 code with the
        // table filters, which costs an encode more; and of an ARM64 image's two filters, the
        // ARM64 one and its fallback (the unwind tables', which never lost), only the fallback,
        // not both to compare (14 ARM64 tuning pairs at level 4: the same size at the median,
        // +1.5% at most, for 0.56-0.78x the encode; exec round 74).
        .map(|c| if options.single { filter::fallback(c, base, new).unwrap_or(filter::Choice { filter: c.filter & !filter::ARM64_CODE, ..c }) } else { c });
    // Go's function table from level 4 up too ([`filter::with_go`]), without the ARM64 code
    // filter, which the format does not pair with it. Research: `NDT_GOABOVE=0` up to the default
    // level only.
    if options.tuned().level > DEFAULT_LEVEL && tune::get("GOABOVE", 1) == 1 {
        let tables = choice.map(|c| filter::Choice { filter: c.filter & !filter::ARM64_CODE, ..c });
        let go = filter::with_go(tables, base, new);
        if go.is_some_and(|g| g.filter & filter::GO_FUNCS != 0) {
            return go;
        }
    }
    choice
}

/// Everything of [`encode_with`] but the coding of filtered inputs.
#[allow(clippy::disallowed_methods)] // encoder: a layer's header (a few bytes, or tables smaller than the data held) and the inner delta held
fn unfiltered(base: &[u8], new: &[u8], options: Options) -> Unfiltered {
    if options.tuned().level == 0 {
        return Unfiltered::Done((encode_raw(base, new, options, false), None));
    }
    let choice = filter_choice(base, new, options);
    // The DEX and PE filters never lost: no unfiltered delta to compare with.
    if choice.is_some_and(|c| c.filter == filter::DEX_OFFSETS)
        && let Some((maps, remapped)) = dex::maps(base, new)
            .filter(|maps| !maps.is_identity())
            .map(|maps| {
                let remapped = dex::remapped(base, &maps);
                (maps, remapped)
            })
            // Empty where the remap walks past its bound (a crafted DEX).
            .filter(|(_, remapped)| remapped.len() == base.len() && remapped != base)
    {
        let mut table = Vec::new();
        dex::write_maps(&maps, &mut table);
        let mut delta = vec![filter::FILTER_BYTE];
        write_varint(&mut delta, filter::DEX_OFFSETS);
        write_varint(&mut delta, table.len() as u64);
        delta.extend_from_slice(&table);
        // Each place the maps change costs the delta without them a literal and a copy to set
        // right, about a byte, so that one can be the smaller only where they change fewer
        // places than they take bytes. Coding it wherever the delta came out under 4 KB took
        // 6-9x the encode of light updates (9-11 MB DEX: L3 1.8-2.9G instructions, 13.5-16.9G
        // with it; 72-240 KB against 0.6-3.9 KB).
        let places = changed_places(base, &remapped, delta.len());
        let maps_len = delta.len();
        delta.extend_from_slice(&encode_at_least_as_small(&remapped, new, options.tuned().outer_work(DEX_LAYER_WORK * base.len() as u64 / 10)));
        if places < maps_len {
            let body = encode_at_least_as_small(base, new, options.tuned());
            if body.len() < delta.len() {
                return Unfiltered::Done((body, None));
            }
        }
        return Unfiltered::Done((delta, None));
    }
    let choice = choice.filter(|c| c.filter != filter::DEX_OFFSETS);
    let never_lost = choice.is_some_and(|c| filter::never_lost(c.filter));
    let ((delta, delta_time), priced) = {
        #[cfg(feature = "containers")]
        // The fastest level leaves archives compressed: rebuilding their streams costs about
        // as much as compressing them again, which loses wherever bandwidth is plentiful. So
        // does level 2 in executables: their embedded streams (Go's compressed assets) never
        // paid for their rebuild there (0 of 162 matrix pairs smaller, 37% of the CPU time;
        // gitea 28.0.0 -> 28.1.0 11.0 -> 2.8 s for the same bytes); level 3 keeps them (11 of
        // 162 smaller, gitea 1.93x).
        let expand = Options::layer(options.switch(SW_CONTAINERS), options.tuned().level > 1 && !(options.tuned().level == 2 && filter::executable(new)))
            && tune::get("CONTAINERS", 1) == 1
            && (container::has_control_bytes(new) || container::has_control_bytes(base));
        #[cfg(not(feature = "containers"))]
        let expand = false;
        // Level 2 codes the plain delta first, the budget a container must beat with its
        // charge for decoding more slowly (`container::encode`; office documents' level 2 encode
        // 22x level 1's for containers that then lost).
        let level2 = options.tuned().level == 2;
        let plain = (expand && level2).then(|| phases::during("plain", 0, || plain_delta(base, new, options)));
        #[cfg(feature = "containers")]
        let budget = plain.as_ref().map(|(plain, _)| (plain.len(), decode_time(delta_work(plain, base.len(), new.len()))));
        #[cfg(feature = "containers")]
        let expanded = if expand { container::encode(base, new, options, true, budget) } else { Err(false) };
        #[cfg(not(feature = "containers"))]
        let expanded: Result<(Vec<u8>, u64, bool), bool> = Err(false);
        // Levels 2 and 3 put their price on the modelled decoding time ([`container_price`];
        // level 2's, a size times decode time product: an arXiv paper's PDF, 1,177,246 bytes
        // decoded in 420 ms through 204 MB of streams, against 1,591,311 in 13 ms plain); levels
        // 4 and up keep the containers wherever smaller.
        let weigh = |(delta, time, _): (Vec<u8>, u64, bool)| (delta, decode_time(time));
        // There, PNG images may cost more to rebuild than they save, and the documents
        // around them (an OpenDocument file's thumbnail) less: the container without them
        // too (odt edits of 295 bytes otherwise came to 22,682, plain).
        #[cfg(feature = "containers")]
        let without_png = match &expanded {
            Ok((.., true)) | Err(true) if level2 => container::encode(base, new, options, false, budget).ok().map(weigh),
            _ => None,
        };
        // Level 3 tries it where the container with them does not pay its price (coding both
        // took its encode of OpenDocument spreadsheets to 1.78x).
        let price = container_price(options.tuned().level).filter(|_| expand);
        #[cfg(feature = "containers")]
        let pngs = !level2 && price.is_some() && matches!(expanded, Ok((.., true)) | Err(true));
        #[cfg(feature = "containers")]
        let expanded = expanded.ok().map(weigh);
        #[cfg(not(feature = "containers"))]
        let (expanded, without_png) = (expanded.ok().map(weigh), None::<(Vec<u8>, u64)>);
        let priced = |time: u64| price.map(|price| (time, price));
        match expanded {
            // A container delta this much smaller than the data leaves the plain delta no chance
            // (level 2, which coded the plain delta first, weighs them).
            Some((expanded, time)) if !level2 && times(expanded.len(), CONTAINER_SURE) <= new.len() as u64 => ((expanded, None), priced(time)),
            // The table filters lost only where the container layer found streams; there the
            // filtered delta stands in for the plain one against the container delta (Go
            // programs with compressed assets: coding all three took about 1.5x two).
            None if never_lost && without_png.is_none() => ((Vec::new(), None), None),
            Some((expanded, time)) if never_lost && !level2 => ((expanded, None), priced(time)),
            expanded => {
                let (delta, delta_time) = plain.unwrap_or_else(|| phases::during("plain", 0, || fallback_delta(base, new, choice, options)));
                let plain_time = decode_time(delta_work(&delta, base.len(), new.len()));
                let charged = |(expanded, time): &(Vec<u8>, u64)| {
                    expanded.len().saturating_add(price.map_or(0, |price| slowdown_charge(expanded.len(), *time, plain_time, price)))
                };
                #[cfg(feature = "containers")]
                let later = || if pngs { container::encode(base, new, options, false, budget).ok().map(weigh) } else { None };
                #[cfg(not(feature = "containers"))]
                let later = || -> Option<(Vec<u8>, u64)> { None };
                // Level 2 coded the container without PNG images too: the one charged less.
                let best = match (expanded, without_png) {
                    (Some(a), Some(b)) => Some(if charged(&b) < charged(&a) { b } else { a }),
                    (a, b) => a.or(b),
                };
                let pays = |c: &(Vec<u8>, u64)| charged(c) < delta.len();
                #[cfg(ndelta_knobs)]
                container_print(best.as_ref(), (delta.len(), plain_time));
                match best.filter(pays).or_else(|| later().filter(pays)) {
                    Some((expanded, time)) => ((expanded, None), priced(time)),
                    None => ((delta, delta_time), None),
                }
            }
        }
    };
    match choice {
        Some(choice) => Unfiltered::Filter(choice, (delta, delta_time), priced),
        // Level 2's choices, and the zstd frame where asked for at another level
        // ([`Options::zstd_after`]: a frame decodes about as fast as level 1's delta, and its time
        // is not modelled). No layer above level 2 weighs times.
        None if options.tuned().level == 2 || options.switch(SW_ZSTD_AFTER) == Some(true) => {
            let (delta, time) = if options.tuned().level == 2 { (raw_if_faster(base, new, delta, options), None) } else { (delta, delta_time) };
            Unfiltered::Done(zstd_after(base, new, options, &delta).map_or((delta, time), |frame| (frame, None)))
        }
        None => Unfiltered::Done((delta, delta_time)),
    }
}

/// Research (`NDT_CONTPRINT=1`): a container delta's size and modelled decoding time against the
/// plain delta's, where the level weighs them.
#[cfg(ndelta_knobs)]
fn container_print(container: Option<&(Vec<u8>, u64)>, (plain, plain_time): (usize, u64)) {
    if tune::get("CONTPRINT", 0) == 1 {
        std::eprintln!("NDTCONT {} {} {plain} {plain_time}", container.map_or(0, |c| c.0.len()), container.map_or(0, |c| c.1));
    }
}

/// The delta the container delta must beat where the plain one was not coded: the fallback
/// filter's ([`filter::fallback`]) where `choice` has one, else the plain delta.
fn fallback_delta(base: &[u8], new: &[u8], choice: Option<filter::Choice>, options: Options) -> Timed {
    match choice.and_then(|c| filter::fallback(c, base, new)) {
        Some(other) => filtered_delta(((Vec::new(), None), None), other, base, new, options),
        None => plain_delta(base, new, options),
    }
}

/// The delta without the container layer, with its modelled decoding time where known.
fn plain_delta(base: &[u8], new: &[u8], options: Options) -> Timed {
    encode_at_least_as_small_timed(base, new, options.tuned())
}

/// Level 2's choice for mostly new binary data (fonts with new outlines, variable fonts): one
/// zstd frame compressed after the base, where clearly smaller than `delta`. zstd's optimal
/// parse and entropy coding fit such data better than the fast layout's static tables, at the
/// same decoding speed or better (Playfair Italic VF 0→4, 1.9 MB: 864,625 bytes decoded in
/// 10 ms against 774,000 in 4 ms; a 15.7 MB CJK font 0→4: 5.10 MB against 4.59 MB).
#[cfg(feature = "zstd")]
#[allow(clippy::disallowed_methods)] // encoder: the zstd frame held and a byte
fn zstd_after(base: &[u8], new: &[u8], options: Options, delta: &[u8]) -> Option<Vec<u8>> {
    let _phase = phases::enter("zstd_after", 0);
    if !options.zstd
        || options.switch(SW_ZSTD_AFTER) == Some(false)
        || tune::get("ZSTDAFTER", 1) == 0
        || new.len() < if is_sfnt(new) { ZSTD_AFTER_MIN_FONT } else { ZSTD_AFTER_MIN }
        || base.len().saturating_add(new.len()) > options.lim().get(limits::at::ZSTD_AFTER_MAX)
        || times(delta.len(), ZSTD_AFTER_SHARE) < new.len() as u64
        || delta.len() >= new.len() - new.len() / ZSTD_AFTER_FRESH
        || encode::looks_textual(new)
        || encode::looks_random(new)
    {
        return None;
    }
    let frame = ndelta_zstd::compress_after(base, new, ZSTD_AFTER_LEVEL)?;
    (frame.len() + 1 < delta.len() / 100 * ZSTD_AFTER_PERCENT).then(|| {
        let mut out = Vec::with_capacity(frame.len() + 1);
        out.push(ZSTD_AFTER_BYTE);
        out.extend_from_slice(&frame);
        out
    })
}

/// Whether `d` starts as an OpenType font does (TrueType or CFF outlines, or a collection).
#[cfg(feature = "zstd")]
fn is_sfnt(d: &[u8]) -> bool {
    matches!(d.get(..4), Some([0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf"))
}

#[cfg(not(feature = "zstd"))]
fn zstd_after(_: &[u8], _: &[u8], _: Options, _: &[u8]) -> Option<Vec<u8>> {
    None
}

/// [`zstd_after`] is tried for new data of at least `ZSTD_AFTER_MIN` bytes (with the base and new
/// data at most [`Limits::zstd_after_max`], default 8 MiB: the tables grow with the window) whose delta is at least
/// `1 / ZSTD_AFTER_SHARE` of it, and less than all but `1 / ZSTD_AFTER_FRESH` (nearly all of it
/// new and already compressed: on 760 matrix pairs the frame won on none of the 51 above 0.8),
/// and kept if at most `ZSTD_AFTER_PERCENT` percent of the delta. Its frames were kept for
/// deltas 0.14-0.46 of the new data (fonts with new outlines, executables) and 0.65-0.78 (PDFs).
/// Only where it is cheap (user, 2026-10-27): about 0.2 s per MiB of base and new data. Up to
/// 32 MiB, on 599 matrix pairs it ran on 42 for 57.8 s and was kept on 15 fonts (3.08 MB
/// saved); up to 8 MiB 5.2 s, 9 kept (0.58 MB). Above, it lost on every executable (yq, kind:
/// 3.2-4.1 s each for a frame 6-7% larger) and won ~10% on six CJK and icon fonts in 2.5-5.8 s.
#[cfg(feature = "zstd")]
const ZSTD_AFTER_MIN: usize = 1 << 20;
/// Fonts from 32 KiB (2026-10-29, LOG): at level 2 on the matrix fonts, 98 of 590 pairs took
/// the frame (geo -3.3% per file, 43% of files >1% smaller, none larger) for 0.86x encode
/// speed; the other kinds gained nearly nothing below 1 MiB (images -0.03%, executables -0.01%)
/// for 0.89-0.96x encode speed.
#[cfg(feature = "zstd")]
const ZSTD_AFTER_MIN_FONT: usize = 32 << 10;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_SHARE: usize = 8;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_FRESH: usize = 8;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_PERCENT: usize = 97;
/// libzstd's level 18 parser (btultra): level 19's (btultra2, a second pass) made the frames
/// 0.01-0.08% smaller in total (95 fonts, 216 executables) for 10-15% more encode time.
#[cfg(feature = "zstd")]
pub(crate) const ZSTD_AFTER_LEVEL: i32 = 18;

/// Level 2's choice for small edits of large data: the level 0 delta where it is larger by at
/// most `1/JOIN_MARGIN` (a near-tie, as for every coding that decodes faster) and decodes as
/// pieces of the base and delta written straight out. Decoding then builds no
/// copy of the new data in memory, whose page faults decided such decodes (a 1 MB translation
/// catalog: 45 bytes in 2.90 ms against level 0's 65 in 2.42).
fn raw_if_faster(base: &[u8], new: &[u8], delta: Vec<u8>, options: Options) -> Vec<u8> {
    let _phase = phases::enter("raw_if_faster", 0);
    if new.len() < RAW_PIECES_MIN || times(delta.len(), RAW_SHARE) > new.len() as u64 {
        return delta;
    }
    // The pieces check below reads only raw written as one stream, so the alternative is that
    // one (exec round 64; a knobs build with `NDT_RAWPLAN=0` codes it from the workers' plan).
    let raw = encode_raw(base, new, options, raw_plan_mode() != 0);
    if raw.len() <= delta.len() + delta.len().checked_div(tune::get("RAWTIE", JOIN_MARGIN)).unwrap_or(0)
        && matches!(raw::pieces(base, &raw, Lim::none(usize::MAX)), Ok(Some(_)))
    {
        raw
    } else {
        delta
    }
}

/// [`raw_if_faster`] applies from this size of new data, to deltas at most `1 / RAW_SHARE` of
/// it.
const RAW_PIECES_MIN: usize = 256 << 10;
/// The logical jobs of level 0's raw plan ([`raw_plan_mode`] 2, the default; exec round 64).
pub(crate) const RAW_PLAN_JOBS: usize = 8;
/// Bytes a segment of segmented raw output adds at most against one stream: its two length
/// varints (at most 10 bytes each for any slice) and its first base copy's offset from cursor 0
/// rather than from the cursor before (at most 10).
pub(crate) const RAW_SEGMENT_FRAMING: usize = 30;
const RAW_SHARE: usize = 64;

/// The places where `a` and `b` differ (runs of differing bytes, and their lengths), counted
/// up to `limit`.
fn changed_places(a: &[u8], b: &[u8], limit: usize) -> usize {
    let n = a.len().min(b.len());
    let (mut places, mut k) = (usize::from(a.len() != b.len()), 0);
    while places < limit {
        k += encode::match_len(&a[k..n], &b[k..n]);
        if k == n {
            break;
        }
        places += 1;
        while k < n && a[k] != b[k] {
            k += 1;
        }
    }
    places
}

/// A delta without its version byte, no larger than the next lower level's: the levels above
/// the default parse differently, not strictly better, so each also tries the ones below (levels 5
/// and 6 not level 4's parse, [`level4_inside`]), but level 4, level 5's parse once
/// (`Options::single`). The default does not, to keep its speed, nor level 2, whose deltas are
/// for fast decoding (level 1's of a CSV were smaller but decoded half as fast).
fn encode_at_least_as_small(base: &[u8], new: &[u8], options: Options) -> Vec<u8> {
    encode_at_least_as_small_timed(base, new, options).0
}

/// [`encode_at_least_as_small`] and the kept body's modelled decoding time, where known (cycles
/// beyond the start, [`encode::Config::chosen_body`]).
fn encode_at_least_as_small_timed(base: &[u8], new: &[u8], options: Options) -> (Vec<u8>, Option<u64>) {
    encode_chain(base, new, options, None)
}

/// How level 5 or 6 (coding its own chain, [`encode_chain`]) holds level 4's delta.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level4 {
    /// Not at all: the chain goes from level 5 straight to the default level.
    Neither,
    /// Level 4's own delta, weighed with the chain's bodies at the level's cap
    /// ([`encode::Config::chosen_body`]).
    Own,
    /// A body of the internal level 4 in the chain, as a level of its own.
    Body,
    /// Both (research).
    Both,
}

/// How level 5 or 6 (`level`) holds level 4's delta for `new` ([`Level4`]). Text: level 4's own
/// delta ([`Level4::Own`]), as its level 4 parse is level 5's own, so the delta costs its coding
/// only (core rounds 34-35, 860 text tuning pairs: level 5 encodes in 0.83 of the time per pair,
/// level 6 in 0.92, total size unchanged). Where the bodies' times are modelled the cap may keep a
/// faster, larger body, as between the chain's own bodies; layers above the chain (words,
/// containers) choose apart, so a public level 5 can still be larger than level 4. Other data:
/// not at all ([`Level4::Neither`]), as there level 4's delta needs a parse of its own (level 5
/// prices binary literals for the mixed models) and it rarely won, by little (core round 41:
/// executables' level 5 encodes in 0.74 of the time, fonts' in 0.83, the median size unchanged;
/// of 172 tuning fonts at level 5, 6 larger, 3 by over 2%, one CJK font by 16.5%). With `ndelta_knobs`, `NDT_L5L4` / `NDT_L6L4`
/// choose: 0 [`Level4::Body`], 1 [`Level4::Own`], 2 [`Level4::Both`], 3 (the rule above, the
/// default), 4 (as 2 for text, as 0 for other data), 5 (as 1 for text, as 0 for other data: the
/// rule before round 41), 6 [`Level4::Neither`].
fn level4_inside(new: &[u8], level: u8, own: bool) -> Level4 {
    let knob = match level {
        5 if own => tune::get("L5L4", 3),
        6 if own => tune::get("L6L4", 3),
        _ => 0,
    };
    let text = || encode::looks_textual(new);
    match knob {
        1 => Level4::Own,
        2 => Level4::Both,
        3 | 5 if text() => Level4::Own,
        3 | 6 => Level4::Neither,
        4 if text() => Level4::Both,
        _ => Level4::Body,
    }
}

/// Level 4's options ([`Options::level`]) with the caller's (level 5's or 6's) other settings:
/// from level 6 also without its order-2 text model and zstd's high levels.
pub(crate) const fn level4_options(options: Options) -> Options {
    Options { level: 5, single: true, order2: false, zstd_high: false, word_parts: true, ..options.with_switch(SW_XZ_HIGH, options.xz_high_at(5)) }
}

/// The levels [`encode_chain`] codes for `options` at `level`, highest first (the smallest delta
/// wins, the lower level on ties: it decodes at least as fast; level 6's mixed models took 5x level
/// 3's fast layout's cycles for the same 40 bytes of a 54 KB source file), and whether level 4's
/// own delta is weighed with them ([`level4_inside`]).
#[allow(clippy::disallowed_methods)] // at most 6 options a level chain
fn chain_of(new: &[u8], options: Options, level: u8) -> (Vec<Options>, bool) {
    let mut chain = vec![options];
    // Level 2 codes binaries in level 1's layout, which decodes as fast from level 1's own
    // parse, sometimes smaller (fonts: 12,433 against 14,224 bytes); on text level 1 decoded
    // slower (a CSV in 12 ms against 6).
    if level == 2 && !encode::looks_textual(new) {
        chain.push(Options { level: 1, ..options });
    }
    // Research (level 4 trial): `NDT_FALLBACK=0` tries no lower level, `NDT_FALLBACK=3` goes
    // straight to level 3.
    // Levels 5 and 6 code no body of the internal level 4: level 5's chain is 5, 3, level 6's
    // 6, 5, 3; text weighs level 4's own delta (coded below, from their parses) ([`level4_inside`]).
    let mode = level4_inside(new, level, !options.single);
    let four = matches!(mode, Level4::Own | Level4::Both);
    // Level 6 weighing level 5's own delta ([`level_below_own`]) codes only its own body (or
    // level 5's parse in its coding) and the default level's, the anchor of its cap.
    let own_only = level == Options::MAX_LEVEL && options.weighed & Weigh::OWN_ONLY != 0;
    if own_only && options.weighed & Weigh::NO_OWN_PARSE != 0 {
        chain[0] = options.lower(5);
    }
    // Research `NDT_L6L5=2`: without the default level's body.
    if own_only && options.weighed & Weigh::NO_DEFAULT == 0 {
        chain.push(options.lower(DEFAULT_LEVEL));
    }
    let four = four && !own_only;
    if !options.single && !own_only {
        loop {
            let last = chain[chain.len() - 1].level.min(Options::MAX_LEVEL);
            if matches!(mode, Level4::Own | Level4::Neither) && last == 5 {
                chain.push(options.lower(DEFAULT_LEVEL));
                break;
            }
            let fallback = tune::get("FALLBACK", usize::from(last) - 1);
            if last <= 2 || last == DEFAULT_LEVEL || fallback == 0 {
                break;
            }
            let lower = u8::try_from(fallback.min(usize::from(last) - 1)).unwrap_or(DEFAULT_LEVEL);
            // Level 6's level 5 takes the random-data rule above too, and then stops there.
            if lower == 5 && tune::get("RANDL4", 1) == 1 && encode::looks_random(new) {
                chain.push(Options { single: true, ..options.lower(lower) });
                break;
            }
            chain.push(options.lower(lower));
        }
    }
    (chain, four)
}

/// [`encode_at_least_as_small_timed`] with the suffix array and the parses of a level that
/// codes this one too (`lent`).
#[allow(clippy::disallowed_methods)] // one entry a level of the chain: at most 7
fn encode_chain(base: &[u8], new: &[u8], options: Options, lent: Option<(&encode::SaCell, &encode::ParseMemo)>) -> (Vec<u8>, Option<u64>) {
    let level = options.level.min(Options::MAX_LEVEL);
    // Level 5 codes data that looks random throughout (compressed packages kept compressed) as
    // level 4 does: its own body and the lower levels' came within 0.07% of level 4's at 2.5x
    // the time (72 package pairs: CPU 1,244 -> 504 s, +0.07%, nftables +0.33%; 432 images
    // 0.94x, +0.01%; fonts unchanged). Level 6 keeps all three.
    let options = if level == 5 && !options.single && tune::get("RANDL4", 1) == 1 && encode::looks_random(new) {
        Options { single: true, ..options }
    } else {
        options
    };
    let (chain, four) = chain_of(new, options, level);
    // Small inputs are one or a few segments, so each body alone leaves threads idle: they are
    // coded at once (larger ones fill every thread on their own).
    let threads = if new.len() < PARALLEL_BODIES_BELOW {
        let levels: Vec<u8> = chain.iter().map(|o| o.level).collect();
        options.job_threads(new.len(), &levels)
    } else {
        1
    };
    // One suffix array for the chain, over its own level's limit ([`encode::SaCell`]); level 4's
    // own delta inside level 5 borrows it (the same limit: level 4 is level 5's table, once).
    let own = (encode::SaCell::new(options.config().sa_max()), encode::ParseMemo::new());
    let (sa, memo) = lent.unwrap_or((&own.0, &own.1));
    let memo = (four || lent.is_some()).then_some(memo);
    let over_cap: Vec<core::sync::atomic::AtomicBool> = chain.iter().map(|_| core::sync::atomic::AtomicBool::new(false)).collect();
    // Set-aside codings only where the chain weighs times (above the default level), and, as a
    // research option, for the fastest level's body (level 1's own, level 2's of binary data) its
    // parse written as level 0's (`Shared::encode_whole`, `NDT_KEEPRAW=1`).
    let raw_too = level <= 2 && tune::get("KEEPRAW", 0) == 1;
    let alternatives: Vec<Alternatives> = if level > DEFAULT_LEVEL || raw_too { chain.iter().map(|_| sync::Lock::new(Vec::new())).collect() } else { Vec::new() };
    // Parses are kept only from bodies whose parse level 4's could be (level 5 and below): level
    // 6's settings are never level 4's, and its parses would only take memory.
    let memo_of = |o: Options| memo.filter(|_| o.level <= 5);
    let unpriced: Vec<core::sync::atomic::AtomicBool> = chain.iter().map(|_| core::sync::atomic::AtomicBool::new(false)).collect();
    let mut bodies = parallel(chain.len(), threads, |k| encode_body(base, new, chain[k], (sa, memo_of(chain[k])), (&over_cap[k], &unpriced[k], alternatives.get(k))));
    // A level above the default that codes only its own body, where its cap refused a smaller
    // coding for its decoding time, also codes the default level's and weighs the two within its
    // cap (an x86 PE fzf build at level 4: its own coding without approximate copies 4x the size
    // of level 3's, which decodes within level 4's cap). Only there: the encode of such pairs
    // only, kept where its time is modelled.
    // Research (an option with an encode cost): `NDT_L4LOWER=N` also where its own body is at
    // most N bytes (level 3's parse beat level 5's by a few bytes on small text deltas).
    // Which bodies are the default level's ([`encode::Config::chosen_body_with`]).
    let mut default: Vec<bool> = chain.iter().zip(&unpriced).map(|(o, u)| o.level == DEFAULT_LEVEL && !u.load(core::sync::atomic::Ordering::Relaxed)).collect();
    let small = bodies[0].0.len() <= tune::get("L4LOWER", 0);
    if chain.len() == 1 && level > DEFAULT_LEVEL && (over_cap[0].load(core::sync::atomic::Ordering::Relaxed) || small) {
        #[cfg(ndelta_knobs)]
        if tune::get("LOWERPRINT", 0) == 1 {
            std::eprintln!("NDTLOWER {} {}", new.len(), bodies[0].0.len());
        }
        let lower = Options { single: false, ..options.lower(DEFAULT_LEVEL) };
        let lower_unpriced = core::sync::atomic::AtomicBool::new(false);
        let body = encode_body(base, new, lower, (sa, memo), (&core::sync::atomic::AtomicBool::new(false), &lower_unpriced, None));
        if body.1.is_some() {
            bodies.push(body);
            default.push(!lower_unpriced.load(core::sync::atomic::Ordering::Relaxed));
        }
    }
    // The codings the bodies' encoders set aside (level 5's parse without the mixed literal
    // models where the mixed coding was kept, level 4's coding of it): finished deltas, weighed
    // with the bodies, so that the cap refusing a body's coding leaves its other one rather than
    // a lower level's larger body.
    // Each right after its body: on ties the lower level's body wins, as it decodes at least
    // as fast.
    let mut set_aside: Vec<Vec<(Vec<u8>, Option<u64>)>> = alternatives.iter().map(|a| core::mem::take(&mut *a.lock())).collect();
    // Level 4's own delta, weighed with the bodies like one of them, just above the chain's
    // level 3 body: it codes level 5's parse where that is its parse too ([`encode::ParseMemo`]),
    // and its level 3 body is level 5's.
    if four {
        let level4 = encode_chain(base, new, level4_options(options), Some((sa, memo.unwrap_or(&own.1))));
        #[cfg(ndelta_knobs)]
        if tune::get("L5L4CHECK", 0) == 1 {
            // Research check: the same delta as level 4 coded on its own.
            let alone = encode_at_least_as_small_timed(base, new, level4_options(options));
            assert!(alone.0 == level4.0 && alone.1 == level4.1, "level 4 inside level 5 differs: {} vs {}", level4.0.len(), alone.0.len());
        }
        let at = chain.iter().position(|o| o.level <= DEFAULT_LEVEL).unwrap_or(chain.len());
        bodies.insert(at, level4);
        default.insert(at, false);
        set_aside.insert(at.min(set_aside.len()), Vec::new());
    }
    if set_aside.iter().any(|a| !a.is_empty()) {
        (bodies, default) = with_set_aside(bodies, set_aside, &default);
    }
    // Above the default level, where every body's decoding time is modelled, the level's cap
    // between them ([`encode::Config::chosen_body`]); else the smallest. Not level 2's binaries
    // (its own body and level 1's): there the model put 29 of 52 bodies it refused within the
    // 1.25x cap, measured, 13% larger for nothing (99 tuning executables, LOG 2026-11-08 core
    // round 23).
    let times: Option<Vec<(usize, u64)>> = bodies.iter().map(|(body, time)| time.map(|t| (body.len(), t))).collect();
    let chosen = times
        .filter(|_| level > DEFAULT_LEVEL)
        .and_then(|times| options.tuned().config().chosen_body_with(&times, base.len(), default.iter().position(|&d| d)));
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        let all: Vec<String> = bodies.iter().map(|(b, t)| alloc::format!("{}:{}", b.len(), t.map_or(-1, i128::from))).collect();
        std::eprintln!("NDTBODY {level} {} {} {chosen:?} {}", base.len(), new.len(), all.join(","));
    }
    if let Some(k) = chosen {
        bodies.into_iter().nth(k).unwrap_or_default()
    } else {
        bodies
            .into_iter()
            .rev()
            .reduce(|below, body| if below.0.len() <= body.0.len() { below } else { body })
            .unwrap_or_default()
    }
}

/// `bodies` (each the default level's where `default` says so) with the codings their encoders
/// set aside (`set_aside`), each right after its body; those are never the default level's.
#[allow(clippy::disallowed_methods)] // one a body of the level chain: a few
fn with_set_aside(bodies: Vec<Timed>, mut set_aside: Vec<Vec<Timed>>, default: &[bool]) -> (Vec<Timed>, Vec<bool>) {
    let mut all = Vec::with_capacity(bodies.len() + set_aside.len());
    let mut flags = Vec::with_capacity(all.capacity());
    for (k, body) in bodies.into_iter().enumerate() {
        all.push(body);
        flags.push(default.get(k).copied().unwrap_or(false));
        let aside = set_aside.get_mut(k).map(core::mem::take).unwrap_or_default();
        flags.extend(aside.iter().map(|_| false));
        all.extend(aside);
    }
    (all, flags)
}

/// [`encode_one`] of text, with the delta's modelled decoding time where it is the kept body of
/// [`encode_at_least_as_small`] (no filter, container or stream around it: the same delta);
/// else [`encode_one`]'s delta and no time.
#[cfg(feature = "words")]
pub(crate) fn encode_text_timed(base: &[u8], new: &[u8], options: Options) -> (Vec<u8>, Option<u64>) {
    let level = options.tuned().level;
    // The word layer's inner text (`Options::text`) is never a container: its control bytes are
    // the layer's word codes. Taken as one, every word-layer delta came back untimed, and the
    // caps it is weighed under could not apply (a lockfile kept at 5.8x the decoding time for
    // 0.5%; consolidation C9).
    #[cfg(feature = "containers")]
    let containers = options.switch(SW_CONTAINERS) != Some(false) && !options.text && (container::has_control_bytes(new) || container::has_control_bytes(base));
    #[cfg(not(feature = "containers"))]
    let containers = false;
    if level < DEFAULT_LEVEL || containers || filter::choice(base, new, level, options.jvm_maps()).is_some() {
        return (encode_one(base, new, options), None);
    }
    encode_at_least_as_small_timed(base, new, options.tuned())
}
