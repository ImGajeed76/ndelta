//! Deflate streams rebuilt: zlib's settings, corrections, or a base stream followed.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Where a stream zlib wrote is rebuilt following its base stream's tokens: levels 2 to 4,
/// whose decoding comes first, take it whatever the exceptions cost; levels 5 and 6, whose
/// size does, where it needs none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Follow {
    Any,
    Exact,
}

/// Streams whose corrections are at least `1 / DOUBTFUL_SHARE` of their compressed bytes are
/// expanded only where they pay ([`expansion_sizes`]).
pub(super) const DOUBTFUL_SHARE: usize = 20;

/// The base stream most like each new stream `changed` of `found` (its index): the zip entry of
/// the same name (the first), else the base's stream of the same kind (PNG or not; another
/// method only where `any`) whose plain text is closest in length (the first of those). From an
/// index of the base's streams made once (C26, sweep W117/W118: each walked them all, time
/// quadratic in a zip's entries).
pub(super) fn counterparts((base, base_streams): (&[u8], &[Stream]), (new, found): (&[u8], &[Stream]), changed: &[usize], any: bool) -> Vec<Option<usize>> {
    let mut named: BTreeMap<&[u8], usize> = BTreeMap::new();
    for (k, b) in base_streams.iter().enumerate().rev() {
        if let Some(name) = &b.name {
            #[allow(clippy::disallowed_methods)] // one a stream of the base, held
            named.insert(&base[name.clone()], k);
        }
    }
    // By kind (PNG, then another method unless `any`) and plain length, then index.
    let key = |png: bool, other: bool, len: usize| u64::from(png) << 63 | u64::from(other && !any) << 62 | len as u64;
    let of = |k: usize| key(base_streams[k].kind.png(), base_streams[k].kind.other_method(), base_streams[k].plain.len());
    let order = crate::order_by_key(base_streams.len(), of);
    changed
        .iter()
        .map(|&j| {
            let s = &found[j];
            if let Some(&k) = s.name.as_ref().and_then(|name| named.get(&new[name.clone()])) {
                return Some(k);
            }
            // The first at the least length at or above, and the first at the most below.
            let want = key(s.kind.png(), false, s.plain.len());
            let first = |want: u64| order.partition_point(|&k| of(k) < want);
            let at = first(want);
            let below = at.checked_sub(1).map(|p| order[first(of(order[p]))]);
            let kind = |k: &usize| of(*k) >> 62 == want >> 62;
            order.get(at).copied().filter(kind).into_iter().chain(below.filter(kind)).min_by_key(|&k| (of(k).abs_diff(want), k))
        })
        .collect()
}

/// The raw deflate data of stream `s` of `data` (of a PNG's, inside its zlib stream).
fn raw_deflate(data: &[u8], start: usize, len: usize, png: bool) -> Option<alloc::borrow::Cow<'_, [u8]>> {
    let bytes = data.get(start..start + len)?;
    if !png {
        return Some(bytes.into());
    }
    let (_, _, zlib) = idat_chunks(bytes, 4)?;
    Some(zlib.get(2..zlib.len().checked_sub(4)?)?.to_vec().into())
}

/// A base stream's packed tokens to guess from (`ndelta_deflate::correct::Base`), as both
/// sides inflate them.
fn base_tokens(data: &[u8], start: usize, len: usize, png: bool) -> Option<Vec<u32>> {
    let raw = raw_deflate(data, start, len, png)?;
    ndelta_deflate::inflate::inflate_packed(&raw, MAX_STREAM_PLAIN).ok()
}

/// A base stream's plain text and packed tokens to guess from: its plain text from `plain`
/// where given (as the expanded base holds it), else inflated again (into room for the `size`
/// bytes it had, not grown by doubling).
fn follow_source<'p>(data: &[u8], (start, len, png, size): (usize, usize, bool, usize), plain: Option<&'p [u8]>) -> Option<(alloc::borrow::Cow<'p, [u8]>, Vec<u32>)> {
    let tokens = base_tokens(data, start, len, png)?;
    let plain = if let Some(p) = plain {
        p.into()
    } else {
        let raw = raw_deflate(data, start, len, png)?;
        ndelta_deflate::inflate::inflate_sized(&raw, MAX_STREAM_PLAIN, size).ok()?.plain
    };
    Some((plain, tokens))
}

/// What expanding new stream `s` (compressed bytes `raw`) is weighed by: the size of a delta of
/// its plain text against `other`'s, and of one of its compressed bytes against `other`'s
/// (both at the level asked for). It pays where the first plus the corrections is smaller.
pub(super) fn expansion_sizes(options: Options, base: &[u8], other: Option<&Stream>, s: &Stream, raw: &[u8]) -> (usize, usize) {
    let _phase = crate::phases::enter("pays_l1", 0);
    let quick = options.containers(false).threads(1);
    let (base_plain, base_raw): (&[u8], &[u8]) = match other {
        Some(b) => (&b.plain, &base[b.start..b.start + b.len]),
        None => (&[], &[]),
    };
    (crate::encode_one(base_plain, &s.plain, quick).len(), crate::encode_one(base_raw, raw, quick).len())
}

/// What rebuilds the `compressed` bytes of stream `s` from its plain text, if they can be
/// rebuilt exactly: the kind of rebuild ([`Kind::Zlib`] where zlib's deflate writes them,
/// else [`Kind::Corrected`], or [`Kind::Followed`] where the corrections guess from the base
/// stream `other`: its index, the base and the stream) and its data.
/// `pays` says whether corrections of a size would pay (asked early, from an estimate); `slow`
/// whether rebuilds as slow as the zstd tool's high levels are allowed.
pub(super) fn corrections(s: &Stream, compressed: &[u8], other: Option<(usize, &[u8], &Stream)>, (threads, slow, follow, charged, limits): (usize, bool, Follow, &dyn Fn(u64) -> bool, &crate::Limits), pays: &dyn Fn(usize) -> bool) -> Option<(Kind, Vec<u8>, u64)> {
    // The base stream is guessed from if it is a deflate stream of the same kind.
    let other = other.filter(|o| !o.2.kind.other_method() && o.2.kind.png() == s.kind.png());
    let source = other.map(|(k, base, b)| (k, base, b.start, b.len, b.kind.png(), b.plain.as_slice()));
    // Its modelled time, deflating as zlib's settings say where it does.
    let timed = |(kind, data, deflating): (Kind, Vec<u8>, Deflating)| {
        let time = rebuild_time(kind, deflating, s.plain.len(), data.len());
        #[cfg(ndelta_knobs)]
        research::note_piece(s.start, kind, deflating, s.plain.len(), data.len(), time);
        (kind, data, time)
    };
    match s.kind {
        Kind::Xz => {
            let mut params = Vec::new();
            xz_params(compressed, &s.plain, threads, limits.get(crate::limits::at::XZ_MEMORY))?.write(&mut params);
            Some(timed((Kind::Xz, params, (0, None))))
        }
        Kind::Zstd => {
            let params = zstd_params(compressed, &s.plain, threads, slow)?;
            Some(timed((Kind::Zstd, params.to_vec(), (params[0], None))))
        }
        Kind::Png | Kind::ZlibPng | Kind::CorrectedPng | Kind::FollowedPng => png_corrections(compressed, &s.plain, source, threads, pays, limits).map(timed),
        Kind::Deflate | Kind::Zlib | Kind::Corrected | Kind::Followed | Kind::ZlibFollowed => {
            match deflate_rebuild(compressed, &s.plain, source, threads, pays, Some((follow, charged)), limits)? {
                Rebuilt::Zlib(data, deflating) => Some(timed((Kind::Zlib, data, deflating))),
                Rebuilt::Following { base, data, deflating, .. } => {
                    #[allow(clippy::disallowed_methods)] // the data held, copied, and a varint
                    let mut out = Vec::with_capacity(data.len() + 4);
                    write_varint(&mut out, base as u64);
                    #[allow(clippy::disallowed_methods)] // within its room: the data held and a varint
                    out.extend_from_slice(&data);
                    Some(timed((Kind::ZlibFollowed, out, deflating)))
                }
                Rebuilt::Corrected(data, followed) => {
                    let (kind, data) = with_base(Kind::Corrected, Kind::Followed, followed, data);
                    Some(timed((kind, data, (0, None))))
                }
            }
        }
    }
}

/// A stream of `plain` bytes rebuilt following its base stream, of which it deflates `deflated`
/// bytes, in bytes deflated: taking the base's tokens and writing the blocks cost about an
/// eighth of deflating (typescript 5.4.2 -> 5.4.3, 32 MB:
/// 0.12 s in all with 2.7% deflated, 0.95 s deflating all, one thread each).
const fn following_work(deflated: usize, plain: usize) -> usize {
    deflated + plain / 8
}

/// The plain bytes of each part `Following::followable` is counted in, on the workers (a fixed
/// size, so that the count does not depend on them).
const FOLLOWABLE_PART: usize = 4 << 20;

/// Plain bytes not deflated that pay for a byte of exceptions ([`deflate_rebuild`]).
const FOLLOW_SAVE: usize = 4096;

/// How a deflate stream is rebuilt ([`deflate_rebuild`]): by zlib's settings (two bytes; and
/// how they deflate), by them following base stream `base` (the settings and exceptions, and
/// how they deflate), or by corrections (guessing from a base stream).
enum Rebuilt {
    Zlib(Vec<u8>, Deflating),
    Following { base: usize, data: Vec<u8>, deflating: Deflating },
    Corrected(Vec<u8>, Option<usize>),
}

/// A base stream to guess from: its index among the base's streams, the base, where the
/// stream is in it, whether it is a PNG's, and its plain text.
type Source<'a> = Option<(usize, &'a [u8], usize, usize, bool, &'a [u8])>;

/// Data of corrections that guess from the base stream `followed` (its index) as kind
/// `followed`, with the index in front; else as kind `plain`.
#[allow(clippy::disallowed_methods)] // a varint and the data held, copied
fn with_base(plain: Kind, followed_kind: Kind, followed: Option<usize>, data: Vec<u8>) -> (Kind, Vec<u8>) {
    match followed {
        Some(k) => {
            let mut out = Vec::with_capacity(data.len() + 4);
            write_varint(&mut out, k as u64);
            out.extend_from_slice(&data);
            (followed_kind, out)
        }
        None => (plain, data),
    }
}

/// What rebuilds the raw deflate stream `deflate` from `plain`: zlib's settings following the
/// base stream `source` where `follow` allows that, else zlib's settings alone, else
/// corrections, which may guess from that base stream (then its index). The parts the
/// followable text is counted in ([`FOLLOWABLE_PART`]) and the bytes the recipe search scales
/// its modelled work from (`ndelta_deflate`'s steps probe) are fixed sizes, not the workers':
/// they decide whether the layer pays (a PDF's stream with its first 512 KiB one byte repeated
/// at level 2: 9,639 B on one or two workers, 301 B on three to eight; hist round 40). The
/// pieces the workers deflate in change only how fast (core round 36: by the job count, one
/// thread deflated a first piece and then the whole again).
fn deflate_rebuild(deflate: &[u8], plain: &[u8], source: Source<'_>, threads: usize, pays: &dyn Fn(usize) -> bool, follow: Option<(Follow, &dyn Fn(u64) -> bool)>, limits: &crate::Limits) -> Option<Rebuilt> {
    // Larger streams (with big streams only) get the direct recipe alone
    // ([`crate::Limits::deflate_analysis_max`]).
    if plain.len() > limits.get(crate::limits::at::DEFLATE_ANALYSIS_MAX) {
        return direct_recipe(deflate, plain, threads).map(|recipe| Rebuilt::Zlib(recipe.to_bytes(), (recipe.settings.level, None)));
    }
    let mut tokens = source.and_then(|(_, base, start, len, png, plain)| Some((plain, base_tokens(base, start, len, png)?)));
    // Following is tried only where the text the base's tokens could cover pays for it (by
    // `Following::followable`, from the plain texts) and level 2's charge on its least modelled
    // time (`charged`) leaves it something to save.
    #[cfg(ndelta_knobs)]
    let follow = follow.filter(|_| crate::tune::get("FOLLOWRULE", 0) != 1);
    // The base's tokens are moved into the following and taken back for the corrections where
    // they are needed after (a copy of them was 134 MB of a 165 MB tar stream's analysis).
    let following_phase = crate::phases::enter("follow", 0);
    let following = match (follow, tokens.take()) {
        (Some((_, charged)), Some((base_plain, base_tokens))) => match ndelta_deflate::zlib::Following::try_new(base_plain, base_tokens) {
            Ok(f) => {
                let part = FOLLOWABLE_PART;
                let takes: usize = crate::sync::parallel(plain.len().div_ceil(part), threads, |i| f.followable(plain, i * part, (i + 1) * part)).into_iter().sum();
                let least = following_work(plain.len() - takes.min(plain.len()), plain.len());
                if least < plain.len() && !charged(FOLLOW_PIECE_WORK[0] + FOLLOW_BYTE_WORK * plain.len() as u64) {
                    Some((base_plain, f))
                } else {
                    tokens = Some((base_plain, f.into_tokens()));
                    None
                }
            }
            Err(t) => {
                tokens = Some((base_plain, t));
                None
            }
        },
        (_, t) => {
            tokens = t;
            None
        }
    };
    drop(following_phase);
    // The stream's tokens against the plain text the scan inflated (checked as they are taken,
    // not inflated a second time).
    let tokens_phase = crate::phases::enter("tokens", 0);
    let inflated = ndelta_deflate::inflate::inflate_tokens_of(deflate, plain).ok()?;
    drop(tokens_phase);
    if inflated.consumed != deflate.len() {
        return None;
    }
    // Pieces for the workers: what the checks find does not depend on them (core round 36), so one
    // thread deflates a stream once, not a first piece and then all of it in pieces.
    let piece = if threads < 2 { usize::MAX } else { plain.len().div_ceil(threads).max(PARALLEL_DEFLATE / 2) };
    // Following that pays but is slower than deflating all: taken only if zlib's settings alone
    // do not give the stream.
    let mut slower = None;
    let follow_find = crate::phases::enter("follow", 0);
    if let (Some((follow, _)), Some((k, ..)), Some(following)) = (follow, source, following.as_ref().map(|f| &f.1))
        && let Some((settings, followed)) = ndelta_deflate::zlib::find_following(&inflated, deflate, following, piece, |n, f| crate::parallel(n, threads, f))
    {
        let mut data = settings.to_bytes().to_vec();
        write_varint(&mut data, followed.exceptions.len() as u64);
        let mut last = 0u32;
        for &e in &followed.exceptions {
            write_varint(&mut data, u64::from(e - last));
            last = e;
        }
        // Following must save deflating, and its exceptions be worth what they save: a byte
        // of them for each `FOLLOW_SAVE` bytes not deflated (at level 9 about 120 us, more than
        // a byte takes to send but on the slowest links). Streams the base's settings did not
        // write follow little and need many (npm: d3, chart.js 98% deflated).
        let saved = plain.len().saturating_sub(following_work(followed.deflated, plain.len()));
        let extra = data.len() - 3;
        let pays = saved > 0 && extra.saturating_mul(FOLLOW_SAVE) <= saved;
        #[cfg(ndelta_knobs)]
        research::set_deflated(followed.deflated);
        #[cfg(ndelta_knobs)]
        let pays = pays || crate::tune::get("FOLLOWRULE", 0) == 2;
        if pays && (follow != Follow::Exact || followed.exceptions.is_empty()) {
            let deflating = (settings.level, Some(followed.steps));
            // And be faster than deflating all of it, by the decode's model ([`rebuild_time`]),
            // the full rebuild trying as many steps a byte as following did where it deflated.
            let full_steps = u64::try_from(u128::from(followed.steps) * plain.len() as u128 / followed.deflated.max(1) as u128).unwrap_or(u64::MAX);
            let faster = followed.deflated == 0
                || rebuild_time(Kind::ZlibFollowed, deflating, plain.len(), data.len()) < rebuild_time(Kind::Zlib, (settings.level, Some(full_steps)), plain.len(), 2);
            #[cfg(ndelta_knobs)]
            let faster = faster || crate::tune::get("FOLLOWRULE", 0) == 2;
            let rebuilt = Rebuilt::Following { base: k, data, deflating };
            if faster {
                return Some(rebuilt);
            }
            slower = Some(rebuilt);
        }
    }
    drop(follow_find);
    let recipe_phase = crate::phases::enter("recipe", 0);
    if let Some((recipe, steps)) = ndelta_deflate::zlib::find_recipe_counted(&inflated, deflate, piece, |n, f| crate::parallel(n, threads, f)) {
        return Some(Rebuilt::Zlib(recipe.to_bytes(), (recipe.settings.level, Some(steps))));
    }
    if slower.is_some() {
        return slower;
    }
    drop(recipe_phase);
    let _correct = crate::phases::enter("correct", 0);
    let tokens = tokens.or_else(|| following.map(|(p, f)| (p, f.into_tokens())));
    let base = tokens.and_then(|(plain, tokens)| correct::Base::from_packed(plain, tokens));
    let data = correct::corrections_if_up_to(&inflated, deflate, base.as_ref(), pays, limits.get(crate::limits::at::CORRECTIONS_FULL_MAX))?;
    let followed = source.filter(|_| correct::reuses(&data)).map(|s| s.0);
    Some(Rebuilt::Corrected(data, followed))
}

/// The zlib settings that write `deflate` from `plain`, tried directly: for streams larger than
/// `MAX_STREAM_PLAIN` (`Scan::big`), whose token list and second plain copy for
/// [`ndelta_deflate::zlib::find_recipe`] took 3 GB more for a 1.7 GB kernel tar. Each setting is
/// tried on a prefix first (all of its output but the last block agrees with the stream's start
/// when the setting is right), then on all of it. None: the stream stays compressed (corrections
/// of that size would need that memory again).
fn direct_recipe(deflate: &[u8], plain: &[u8], threads: usize) -> Option<Recipe> {
    use ndelta_deflate::zlib::{Settings, deflate as zlib_deflate};
    for level in [6u8, 9, 1, 2, 3, 4, 5, 7, 8] {
        let settings = Settings { level, ..Settings::default() };
        let probe = zlib_deflate(&plain[..plain.len().min(RECIPE_PROBE)], settings);
        let agree = probe.len().saturating_sub(RECIPE_PROBE_TAIL);
        if agree == 0 || deflate.get(..agree) != probe.get(..agree) {
            continue;
        }
        if zlib_rebuild_any(plain, Recipe { settings, chunks: None }, (usize::MAX, threads)).as_deref() == Some(deflate) {
            return Some(Recipe { settings, chunks: None });
        }
    }
    None
}

/// Plain bytes [`direct_recipe`] tries a setting on first, and the output bytes at its end it
/// leaves out of the comparison (the last block, which the rest of the stream changes).
const RECIPE_PROBE: usize = 8 << 20;
const RECIPE_PROBE_TAIL: usize = 1 << 16;

/// What rebuilds the IDAT chunks `compressed` of a PNG from their zlib stream's plain text:
/// the chunk sizes, the zlib header and a zlib recipe (and how it deflates) or corrections, if the
/// chunks come out exactly as they are (their CRCs and the Adler-32 checksum right).
#[allow(clippy::disallowed_methods)] // encoder: the stream's corrections and sizes, fewer than its bytes held
fn png_corrections(compressed: &[u8], plain: &[u8], source: Source<'_>, threads: usize, pays: &dyn Fn(usize) -> bool, limits: &crate::Limits) -> Option<(Kind, Vec<u8>, Deflating)> {
    let (_, sizes, zlib) = idat_chunks(compressed, 4)?;
    let deflate = &zlib[2..zlib.len() - 4];
    let adler = adler32(plain);
    let sizes = IdatSizes::Listed(sizes);
    if zlib[zlib.len() - 4..] != adler.to_be_bytes() || idat_frame(&zlib, &sizes)? != compressed {
        return None;
    }
    let IdatSizes::Listed(sizes) = sizes else { return None };
    let mut out = Vec::new();
    write_idat_sizes(&mut out, &sizes);
    out.extend_from_slice(&zlib[..2]);
    let (data, followed) = match deflate_rebuild(deflate, plain, source, threads, pays, None, limits)? {
        Rebuilt::Zlib(data, deflating) => {
            out.extend_from_slice(&data);
            return Some((Kind::ZlibPng, out, deflating));
        }
        Rebuilt::Corrected(data, followed) => (data, followed),
        Rebuilt::Following { .. } => return None,
    };
    out.extend_from_slice(&data);
    let (kind, out) = with_base(Kind::CorrectedPng, Kind::FollowedPng, followed, out);
    Some((kind, out, (0, None)))
}

/// The zlib recipe in `these` for `plain` bytes of plain text, as encoders write it: settings
/// among those they try (`Settings::canonical`), pieces only at a level above 0 and no larger
/// than the plain text.
fn recipe_for(these: &[u8], plain: usize) -> Option<Recipe> {
    let r = Recipe::from_bytes(these)?;
    let pieces = r.chunks.is_none_or(|c| r.settings.level > 0 && c.size <= plain);
    (r.settings.canonical() && pieces).then_some(r)
}

/// The IDAT chunks of a PNG stream rebuilt from its plain text and `these` corrections, in
/// new data of `max_out` remaining bytes (12 for each chunk at least).
fn png_rebuild(plain: &[u8], these: &[u8], (max_out, threads): (usize, usize), zlib: bool, base: Option<&correct::Base<'_>>) -> Option<Vec<u8>> {
    let mut pos = 0;
    let sizes = read_idat_sizes(these, &mut pos, max_out / 12).ok()?;
    let header = these.get(pos..pos + 2)?;
    let data = these.get(pos + 2..)?;
    let deflate = if zlib {
        zlib_rebuild(plain, recipe_for(data, plain.len())?, (max_out.saturating_sub(18), threads))?
    } else {
        corrections_rebuild(plain, data, base, max_out.saturating_sub(18), threads)?
    };
    #[allow(clippy::disallowed_methods)] // the deflate stream held, copied, and 6 bytes
    let mut zlib = Vec::with_capacity(deflate.len() + 6);
    #[allow(clippy::disallowed_methods)] // within its room: the deflate stream and 6 bytes
    zlib.extend_from_slice(header);
    #[allow(clippy::disallowed_methods)] // within its room: the deflate stream and 6 bytes
    zlib.extend_from_slice(&deflate);
    drop(deflate);
    #[allow(clippy::disallowed_methods)] // within its room: the deflate stream and 6 bytes
    zlib.extend_from_slice(&adler32(plain).to_be_bytes());
    idat_frame(&zlib, &sizes)
}

/// Where one of the base's streams is (start, length, whether a PNG's, length of its plain
/// text), and its plain text in the expanded base if that is the stream's own (not remapped).
pub(super) type Place<'a> = ((usize, usize, bool, usize), Option<&'a [u8]>);

/// The [`Place`]s of the base's streams at `places`, their plain texts at `ranges` of
/// `base_plain` (where it still holds them), the streams `remaps` names remapped.
pub(super) fn own_places<'p>(places: &[(usize, usize, bool, usize)], ranges: &[core::ops::Range<usize>], base_plain: &'p [u8], remaps: &[RemapTable<'_>]) -> Vec<Place<'p>> {
    let mut remapped: Vec<usize> = remaps.iter().map(|r| r.0).collect();
    crate::sort_indices(&mut remapped);
    places
        .iter()
        .zip(ranges)
        .enumerate()
        .map(|(k, (&place, range))| (place, base_plain.get(range.clone()).filter(|_| remapped.binary_search(&k).is_err())))
        .collect()
}

/// The expanded base as the streams' rebuilds need it: of it only the plain texts of the base
/// streams `followed` (not those remapped: they are inflated again). Where they are at most
/// half of it, they are moved to its front (their ranges with them) and the rest is freed
/// before the streams are rebuilt; in place: copied out they made a peak of their own.
pub(super) fn followed_plains(
    mut base_plain: Vec<u8>,
    ranges: Vec<core::ops::Range<usize>>,
    followed: &[usize],
    remaps: &[RemapTable<'_>],
) -> (Vec<u8>, Vec<core::ops::Range<usize>>) {
    let mut kept: Vec<usize> = followed.iter().copied().filter(|&k| k < ranges.len()).collect();
    crate::sort_indices(&mut kept);
    kept.dedup();
    // Not the remapped ones, met in order (both ascend): each followed one was compared with every
    // remap (pieces times remaps; C24 sweep).
    let mut remapped = remaps.iter().map(|r| r.0).peekable();
    kept.retain(|&k| {
        while remapped.next_if(|&r| r < k).is_some() {}
        remapped.peek() != Some(&k)
    });
    if kept.iter().map(|&k| ranges[k].len()).sum::<usize>() > base_plain.len() / 2 {
        return (base_plain, ranges);
    }
    #[allow(clippy::disallowed_methods)] // one a base stream's range, held
    let mut moved = vec![0..0; ranges.len()];
    let mut to = 0;
    for &k in &kept {
        base_plain.copy_within(ranges[k].clone(), to);
        moved[k] = to..to + ranges[k].len();
        to = moved[k].end;
    }
    base_plain.truncate(to);
    base_plain.shrink_to_fit();
    (base_plain, moved)
}

/// Whether pieces following the base streams `followed` (an index each, `plain` their plain
/// texts' length in all; `cost`: a stream's length and plain length) are rebuilt in work linear in the data: each
/// piece inflates and indexes its stream, so pieces of a byte following one large stream took
/// hours from a 500 KB delta against a real base (council round 17, Opus M1). Within following
/// each stream once, twice the base and four times the pieces' plain texts more; the encoder
/// writes no container past it, the decoder refuses one.
pub(super) fn follows_within((followed, plain): (&[usize], usize), cost: &dyn Fn(usize) -> usize, base_len: usize) -> bool {
    #[allow(clippy::disallowed_methods)] // a copy of the list held
    let mut distinct = followed.to_vec();
    crate::sort_indices(&mut distinct);
    distinct.dedup();
    let sum = |ks: &[usize]| ks.iter().fold(0usize, |s, &k| s.saturating_add(cost(k)));
    sum(followed) <= sum(&distinct).saturating_add(base_len.saturating_mul(2)).saturating_add(plain.saturating_mul(4))
}

/// The base stream a stream of kind `kind` follows, by its rebuilding bytes `these`.
pub(super) fn followed_stream(kind: Kind, these: &[u8]) -> Option<usize> {
    if !matches!(kind, Kind::Followed | Kind::FollowedPng | Kind::ZlibFollowed) {
        return None;
    }
    usize::try_from(read_varint_at(these, &mut 0).ok()?).ok()
}

/// A deflate stream of kind `kind` rebuilt from its plain text and `these` bytes (in up to
/// `max_out` output bytes), with the base and where its streams are for those that guess from
/// one (`places` has a [`Place`] for each); a followed stream's tables taken inside `tables`.
pub(super) fn rebuild_stream(
    kind: Kind,
    plain: &[u8],
    these: &[u8],
    (max_out, threads): (usize, usize),
    (base, places): (&[u8], &[Place<'_>]),
    tables: &crate::sync::Hold<'_>,
) -> Result<Vec<u8>, Error> {
    #[cfg(ndelta_knobs)]
    crate::tune::work::add(
        "cont",
        &[
            ("streams", 1),
            (match kind {
                Kind::Zlib | Kind::ZlibPng => "zlib",
                Kind::ZlibFollowed => "zfollow",
                _ => "corr",
            }, plain.len() as u64),
        ],
    );
    // The base's stream the corrections guess from, or zlib's deflate follows: its packed
    // tokens inflated again.
    let (source, these, _followed) = if matches!(kind, Kind::Followed | Kind::FollowedPng | Kind::ZlibFollowed) {
        let mut pos = 0;
        let k = read_varint_at(these, &mut pos).ok().and_then(|k| usize::try_from(k).ok());
        let &(place, own) = k.and_then(|k| places.get(k)).ok_or(Error::Corrupt)?;
        if place.2 != (kind == Kind::FollowedPng) {
            return Err(Error::Corrupt);
        }
        let source = follow_source(base, place, own).ok_or(Error::Corrupt)?;
        // Its tokens counted, the tables made from them and the stream's own tokens, beyond
        // what inflating it took.
        let more = followed_memory(kind, &source, (plain.len(), max_out), these).saturating_sub(piece_memory(kind, (plain.len(), max_out), these, places));
        (Some(source), &these[pos..], Some(tables.lim(0).take(more)?))
    } else {
        (None, these, None)
    };
    if kind == Kind::ZlibFollowed {
        return source.ok_or(Error::Corrupt).and_then(|source| zlib_following(plain, these, source, (max_out, threads)));
    }
    let follow = match source {
        Some((ref p, tokens)) => Some(correct::Base::from_packed(p, tokens).ok_or(Error::Corrupt)?),
        None => None,
    };
    match kind {
        Kind::ZlibPng | Kind::CorrectedPng | Kind::FollowedPng => png_rebuild(plain, these, (max_out, threads), kind == Kind::ZlibPng, follow.as_ref()),
        Kind::Zlib => recipe_for(these, plain.len()).and_then(|recipe| zlib_rebuild(plain, recipe, (max_out, threads))),
        Kind::Corrected => corrections_rebuild(plain, these, None, max_out, threads),
        Kind::Followed => corrections_rebuild(plain, these, follow.as_ref(), max_out, threads),
        _ => None,
    }
    .ok_or(Error::Corrupt)
}

/// The stream zlib's deflate writes for `plain` with the settings in `these`, following the
/// base stream `source` (its plain text and packed tokens) but at the exceptions in `these`.
fn zlib_following(plain: &[u8], these: &[u8], (base_plain, tokens): (alloc::borrow::Cow<'_, [u8]>, Vec<u32>), (max_out, threads): (usize, usize)) -> Result<Vec<u8>, Error> {
    let mut pos = 2;
    // Each exception takes a byte at least.
    let count = these.get(2..).and_then(|_| read_varint_at(these, &mut pos).ok()).and_then(|c| usize::try_from(c).ok()).filter(|&c| c <= these.len()).ok_or(Error::Corrupt)?;
    // Within what a `Vec` holds (32-bit targets: 512 MiB of corrections declared 2^29
    // exceptions, 2 GiB, and panicked; council round 14 sweep), else too large (it was refused as
    // corrupt; C23, found by the fault injection reaching `held`).
    let exceptions = crate::held(count)?;
    following_exceptions(plain, these, (base_plain, tokens), (max_out, threads), (pos, count, exceptions)).ok_or(Error::Corrupt)
}

/// [`zlib_following`] after the exceptions' count at `pos`, with their room.
fn following_exceptions(plain: &[u8], these: &[u8], (base_plain, tokens): (alloc::borrow::Cow<'_, [u8]>, Vec<u32>), (max_out, threads): (usize, usize), (mut pos, count, mut exceptions): (usize, usize, Vec<u32>)) -> Option<Vec<u8>> {
    let settings = ndelta_deflate::zlib::Settings::from_bytes(*these.first_chunk::<2>()?)?;
    let mut at = 0u32;
    for _ in 0..count {
        let gap = u32::try_from(read_varint_at(these, &mut pos).ok()?).ok()?;
        at = at.checked_add(gap)?;
        #[allow(clippy::disallowed_methods)] // within its room: `count` (`held` above)
        exceptions.push(at);
    }
    if pos != these.len() {
        return None;
    }
    let following = ndelta_deflate::zlib::Following::new(&base_plain, tokens)?;
    #[cfg(ndelta_knobs)]
    {
        count_deflate("zf", settings.level, plain.len());
        // The bytes deflated (the rest takes the base's tokens): following again, counted apart.
        if crate::tune::get("DSTAT", 0) == 1 {
            let followed = ndelta_deflate::zlib::follow_tokens(plain, settings, &following, None, &exceptions, |n, f| crate::parallel(n, threads, f))?;
            count_deflate("zfd", settings.level, followed.deflated);
            count_deflate("zfs", settings.level, usize::try_from(followed.steps).unwrap_or(usize::MAX));
        }
    }
    let width = crate::tune::get("FOLLOW_WIDTH", 2).saturating_mul(threads);
    ndelta_deflate::zlib::deflate_following(plain, settings, (&following, &exceptions), (width, threads == 1 || tiny_blocks(plain, settings), max_out), |n, f| crate::parallel(n, threads, f))
}

/// The stream zlib writes for `plain` as `recipe` says, on `threads` threads: the pieces of a
/// stream written in pieces, or a large one cut into pieces ([`ndelta_deflate::zlib::deflate_parallel`]);
/// `None` past `max_out` bytes, on any number of threads (on several the stream came back whatever
/// its length, and the decode's result depended on the threads; council round 16, Neon H3).
fn zlib_rebuild(plain: &[u8], recipe: Recipe, (max_out, threads): (usize, usize)) -> Option<Vec<u8>> {
    zlib_rebuild_any(plain, recipe, (max_out, threads)).filter(|s| s.len() <= max_out)
}

/// [`zlib_rebuild`], on several threads whatever its length.
fn zlib_rebuild_any(plain: &[u8], recipe: Recipe, (max_out, threads): (usize, usize)) -> Option<Vec<u8>> {
    #[cfg(ndelta_knobs)]
    count_deflate("zl", recipe.settings.level, plain.len());
    #[cfg(ndelta_knobs)]
    if crate::tune::get("DSTAT", 0) == 1 {
        let steps = ndelta_deflate::zlib::chain_steps(plain, recipe.settings);
        count_deflate("zls", recipe.settings.level, usize::try_from(steps).unwrap_or(usize::MAX));
    }
    // Pieces written whole and joined: at most 3.5 bytes a byte of plain text (stored blocks a
    // few bytes long), past what a `Vec` holds on 32-bit targets from 620 MiB on, which panicked
    // (council round 17, Neon H2): from an eighth of it on, on one thread below (the same bytes).
    if recipe.chunks.is_some() && threads > 1 && plain.len() <= isize::MAX.unsigned_abs() / 8 {
        return Some(ndelta_deflate::zlib::deflate_recipe_with(plain, recipe, |n, f| crate::parallel(n, threads, f)));
    }
    if recipe.chunks.is_none() && threads >= 2 && plain.len() >= PARALLEL_DEFLATE && !tiny_blocks(plain, recipe.settings) {
        // Four pieces a thread: pieces deflate at different speeds, and the last to finish
        // decided (a 1.7 GB tar: 10.6 -> 10.2 s with one a thread).
        let piece = plain.len().div_ceil(threads.saturating_mul(crate::tune::get("DEFLATE_PIECES", 4))).max(PARALLEL_DEFLATE / 2);
        // Where the pieces' joined tokens cannot be held (32-bit targets: from 343 MiB of plain
        // text on; C20 sweep N9), on one thread below: the same bytes, written as made.
        if let Some(stream) = ndelta_deflate::zlib::deflate_parallel_within(plain, recipe.settings, piece, |n, f| crate::parallel(n, threads, f)) {
            return Some(stream);
        }
    }
    ndelta_deflate::zlib::deflate_recipe_bounded(plain, recipe, max_out)
}

/// Whether GNU gzip's `--rsyncable` ends a block at more than one in 64 bytes of `plain`: written
/// on several threads, each block's coding was planned and chosen in tables and copied, 50 times
/// the plain text of data whose bytes sum to a sync point at every other byte (council round 17,
/// Neon H2); on one thread (the same bytes) each is written as it is found. Real streams have one
/// about every 4 KiB.
fn tiny_blocks(plain: &[u8], s: ndelta_deflate::zlib::Settings) -> bool {
    use ndelta_deflate::zlib::Tool;
    let win = match s.tool {
        Tool::GzipRsyncable => 4096,
        Tool::GzipRsyncable8K => 8192,
        _ => return false,
    };
    let (mut sum, mut syncs) = (0u64, 0usize);
    for (p, &b) in plain.iter().enumerate() {
        sum += u64::from(b);
        if p >= win {
            sum -= u64::from(plain[p - win]);
            syncs += usize::from(sum.is_multiple_of(win as u64));
        }
    }
    syncs > plain.len() / 64
}

/// A deflate stream rebuilt from its plain text and corrections (guessing from `base`), capped
/// at `max_out` bytes; a large one with the guesses made ahead on all decode threads.
fn corrections_rebuild(plain: &[u8], corrections: &[u8], base: Option<&correct::Base<'_>>, max_out: usize, threads: usize) -> Option<Vec<u8>> {
    #[cfg(feature = "corrections")]
    {
        let piece = if threads > 1 && plain.len() >= PARALLEL_DEFLATE {
            plain.len().div_ceil(threads)
        } else {
            usize::MAX
        };
        correct::rebuild_reusing_bounded(plain, corrections, base, max_out, piece, |n, f| crate::parallel(n, threads, f)).ok()
    }
    #[cfg(not(feature = "corrections"))]
    {
        let _ = (plain, corrections, base, max_out, threads);
        None
    }
}

/// Streams of at least this many plain bytes are deflated in pieces ([`zlib_rebuild`]).
const PARALLEL_DEFLATE: usize = 1 << 20;

/// `f` of each item, in order, on up to `threads` threads taking the next item as they finish
/// one (the items' costs differ a lot).
pub(super) fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    crate::parallel(items.len(), threads, |i| f(&items[i]))
}

#[cfg(all(test, target_pointer_width = "32"))]
mod tests {
    use super::*;

    /// Exceptions past what a `Vec` holds are refused (32-bit targets: 2^29 declared in 512 MiB
    /// of corrections asked for 2 GiB and panicked; council round 14 sweep). Address space only.
    #[test]
    fn exceptions_past_what_a_vec_holds_are_refused() {
        let mut these = alloc::vec![0u8; (512 << 20) + 16];
        these[..2].copy_from_slice(&ndelta_deflate::zlib::Settings::default().to_bytes());
        these[2..7].copy_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x02]);
        assert_eq!(zlib_following(&[], &these, (alloc::borrow::Cow::Borrowed(&[]), Vec::new()), (usize::MAX, 1)), Err(Error::TooLarge));
    }
}

#[cfg(test)]
mod threads_tests {
    use super::*;

    /// The streams followed are kept apart from the remapped ones by search: in time about
    /// linear in their counts (each followed one was compared with every remap: pieces times
    /// remaps, 10^10 for a 1 MB delta; C24 sweep), and as before.
    #[cfg(feature = "std")]
    #[test]
    fn followed_plains_take_time_linear_in_the_remaps() {
        let time = |n: usize| {
            let base_plain = alloc::vec![7u8; 8 * n];
            let ranges: Vec<_> = (0..2 * n).map(|k| k..k + 1).collect();
            let remaps: Vec<RemapTable<'_>> = (0..n).map(|k| (2 * k, CLASS_MAPS, &[][..])).collect();
            let followed: Vec<usize> = (0..2 * n).collect();
            let start = std::time::Instant::now();
            let (plain, moved) = followed_plains(base_plain, ranges, &followed, &remaps);
            let took = start.elapsed();
            assert_eq!((plain.len(), moved[1].clone(), moved[2].clone()), (n, 0..1, 0..0));
            took
        };
        let (small, large) = ((0..3).map(|_| time(4_000)).min().expect("three"), (0..3).map(|_| time(32_000)).min().expect("three"));
        assert!(large.as_nanos() <= 24 * small.as_nanos() + 20_000_000, "{small:?} -> {large:?} for 8 times the streams");
    }

    /// A zlib stream is rebuilt within `max_out` bytes on any number of threads, as on one: past
    /// it none, the same bytes within it (council round 16, Neon H3: on several threads the
    /// stream came back past it, written in pieces or cut into them).
    #[test]
    fn zlib_rebuilds_hold_to_max_out_on_any_threads() {
        use ndelta_deflate::zlib::{Chunks, Settings};
        let mut x = 0x9e37_79b9u32;
        let plain: Vec<u8> = (0..(3usize << 20))
            .map(|k| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if k % 3 == 0 { b'a' } else { x.to_le_bytes()[3] }
            })
            .collect();
        for chunks in [None, Some(Chunks { size: 64 << 10, dictionary: true })] {
            let recipe = Recipe { settings: Settings::default(), chunks };
            let whole = zlib_rebuild(&plain, recipe, (usize::MAX, 1)).expect("a stream");
            for threads in [1, 2, 4] {
                assert_eq!(zlib_rebuild(&plain, recipe, (whole.len(), threads)).as_deref(), Some(&whole[..]), "{chunks:?}, {threads} threads");
                assert_eq!(zlib_rebuild(&plain, recipe, (whole.len() - 1, threads)), None, "{chunks:?}, {threads} threads");
            }
        }
    }
}
