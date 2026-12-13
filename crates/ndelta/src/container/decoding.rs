//! Decoding a container delta: the manifest read, the pieces rebuilt in parallel and assembled.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

pub(super) fn read_usize(data: &[u8], pos: &mut usize) -> Result<usize, Error> {
    let value = read_varint_at(data, pos)?;
    // Beyond the address space (32-bit targets): too large here.
    usize::try_from(value).map_err(|_| Error::TooLarge)
}

/// The length of the data a container delta rebuilds.
pub(crate) fn decoded_len(delta: &[u8]) -> Result<usize, Error> {
    // The header read in the decoder's order: the scan's flags first.
    let (_, mut pos) = read_scan(delta)?;
    let len = read_usize(delta, &mut pos)?;
    crate::layers::check_inner(crate::layers::Kind::Container, inner(delta)?)?;
    Ok(len)
}

/// The scan a container delta names, and where its header goes on.
pub(super) fn read_scan(delta: &[u8]) -> Result<(Scan, usize), Error> {
    let mut pos = 1;
    if delta.first() != Some(&CONTAINER_SCAN_BYTE) {
        return Err(Error::Corrupt);
    }
    let scan = Scan::from_flags(read_varint_at(delta, &mut pos)?)?;
    if scan.xz && !cfg!(feature = "xz") {
        return Err(Error::MissingFeature("xz"));
    }
    if scan.zstd && !cfg!(feature = "zstd") {
        return Err(Error::MissingFeature("zstd"));
    }
    if (scan.correct || scan.follow) && !cfg!(feature = "corrections") {
        return Err(Error::MissingFeature("corrections"));
    }
    Ok((scan, pos))
}

pub(super) fn read_varint_at(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
    Ok(value)
}

/// The maps of filter 5, after the filter number: the base streams they remap, by index among
/// the base's streams, with the kind and bytes of their maps; and the container delta after
/// them.
pub(crate) fn split_remaps(delta: &[u8]) -> Result<(Vec<RemapTable<'_>>, &[u8]), Error> {
    let mut pos = 0;
    let count = read_usize(delta, &mut pos)?;
    // At least one map: encoders write the filter only where a stream is remapped.
    if count == 0 {
        return Err(Error::Corrupt);
    }
    // Room for the maps the bytes left can hold, 3 at least a map, made once (32-bit targets:
    // a 192 MiB delta's maps, 16 bytes each, doubled past what a `Vec` holds and panicked;
    // council round 14, Neon L4).
    let mut pairs = crate::held(count.min(delta.len().saturating_sub(pos) / 3))?;
    let mut next = 0usize;
    for _ in 0..count {
        let k = next
            .checked_add(read_usize(delta, &mut pos)?)
            .ok_or(Error::Corrupt)?;
        let kind = *delta.get(pos).ok_or(Error::Truncated)?;
        // Kinds kept for later versions (0 and 2 retired) are refused as read, before any
        // stream they name is looked for.
        if !matches!(kind, CLASS_MAPS | DEX_OFFSET_MAPS) {
            return Err(Error::UnsupportedVersion);
        }
        pos += 1;
        let len = read_usize(delta, &mut pos)?;
        let end = pos.checked_add(len).ok_or(Error::Corrupt)?;
        #[allow(clippy::disallowed_methods)] // within its room: one a 3 bytes of the delta (`held` above)
        pairs.push((k, kind, delta.get(pos..end).ok_or(Error::Truncated)?));
        pos = end;
        next = k.checked_add(1).ok_or(Error::Corrupt)?;
    }
    // The container delta: none at all is the delta cut short after the maps (truncated).
    match delta.get(pos..) {
        Some(rest) if is_layer(rest) => Ok((pairs, rest)),
        Some([]) => Err(Error::Truncated),
        _ => Err(Error::Corrupt),
    }
}

/// Rebuilds the new data from a container delta; `remaps` lists the base streams to remap
/// first, with their maps (filters 4 and 5).
pub(crate) fn decode(
    base: &[u8],
    delta: &[u8],
    lim: crate::Lim<'_>,
    remaps: &[RemapTable<'_>],
) -> Result<Vec<u8>, Error> {
    let (scan, mut pos) = read_scan(delta)?;
    let new_len = read_usize(delta, &mut pos)?;
    lim.output(new_len)?;
    let manifest = read_manifest(delta, &mut pos, scan)?;
    let skips = if scan.skips { read_skips(delta, &mut pos, base, scan)? } else { Vec::new() };
    let body = delta.get(pos..).ok_or(Error::Truncated)?;
    crate::layers::check_inner(crate::layers::Kind::Container, body)?;
    decode_body(base, (scan, new_len, &manifest, &skips), body, lim, remaps)
}

/// The inner delta of a container delta, its header read without the base (the skip list's
/// entries stepped over as read).
pub(crate) fn inner(delta: &[u8]) -> Result<&[u8], Error> {
    let (scan, mut pos) = read_scan(delta)?;
    read_usize(delta, &mut pos)?;
    read_manifest(delta, &mut pos, scan)?;
    if scan.skips {
        skip_flips(delta, &mut pos)?;
    }
    delta.get(pos..).ok_or(Error::Truncated)
}

/// A stream of a container header's manifest: the gap before it, its kind, its plain length and
/// its corrections' length.
type Entry = (usize, Kind, usize, usize);

/// The manifest of a container header ([`Entry`] per stream).
fn read_manifest(delta: &[u8], pos: &mut usize, scan: Scan) -> Result<Vec<Entry>, Error> {
    let count = read_usize(delta, pos)?;
    // The layer is written only for a stream expanded (encode_with): none is corrupt.
    if count == 0 {
        return Err(Error::Corrupt);
    }
    // Room for the entries the bytes left can hold, 4 at least an entry, made once (32-bit
    // targets: a 256 MiB delta's entries, 16 bytes each, doubled past what a `Vec` holds and
    // panicked; council round 14, Neon L4).
    let mut manifest = crate::held(count.min(delta.len().saturating_sub(*pos) / 4))?;
    for _ in 0..count {
        let gap = read_usize(delta, pos)?;
        let kind = {
            let kind = *delta.get(*pos).ok_or(Error::Truncated)?;
            *pos += 1;
            match kind {
                // preflate's corrections, which older encoders wrote: not rebuilt any more; and
                // kinds kept for later versions.
                0 | 2 | 11.. => return Err(Error::UnsupportedVersion),
                // An xz stream needs no scan flag (version 2's streams came without one): a
                // build without xz refuses it here, as it refuses the other kinds' flags.
                1 if !cfg!(feature = "xz") => return Err(Error::MissingFeature("xz")),
                1 => Kind::Xz,
                3 if scan.zlib => Kind::Zlib,
                4 if scan.zlib => Kind::ZlibPng,
                5 if scan.correct => Kind::Corrected,
                6 if scan.correct => Kind::CorrectedPng,
                7 if scan.follow => Kind::Followed,
                8 if scan.follow => Kind::FollowedPng,
                9 if scan.zstd => Kind::Zstd,
                10 if scan.zlib => Kind::ZlibFollowed,
                _ => return Err(Error::Corrupt),
            }
        };
        trace!("manifest kind", u64::from(*delta.get(*pos - 1).unwrap_or(&0)));
        let plain = read_usize(delta, pos)?;
        let corrections = read_usize(delta, pos)?;
        #[allow(clippy::disallowed_methods)] // within its room: one a 4 bytes of the delta (`held` above)
        manifest.push((gap, kind, plain, corrections));
        if *pos > delta.len() {
            return Err(Error::Truncated);
        }
    }
    // Scan bits 3, 4 and 5 change no scan: encode_with sets each only for an entry that needs it.
    let has = |f: fn(Kind) -> bool| manifest.iter().any(|e| f(e.1));
    if (scan.zlib && !has(|k| matches!(k, Kind::Zlib | Kind::ZlibPng | Kind::ZlibFollowed)))
        || (scan.correct && !has(Kind::corrected))
        || (scan.follow && !has(|k| matches!(k, Kind::Followed | Kind::FollowedPng)))
    {
        return Err(Error::Corrupt);
    }
    Ok(manifest)
}

/// [`decode`] after the header: `body` is the inner delta.
#[allow(clippy::too_many_lines)]
fn decode_body(
    base: &[u8],
    (scan, new_len, manifest, skips): (Scan, usize, &[Entry], &[core::ops::Range<usize>]),
    body: &[u8],
    lim: crate::Lim<'_>,
    remaps: &[RemapTable<'_>],
) -> Result<Vec<u8>, Error> {
    // Its pieces (28 bytes a manifest entry of 4 delta bytes) within what a `Vec` holds (32-bit
    // targets: 77 M entries asked for 2.1 GiB and panicked; council round 14 sweep).
    if manifest.len() > isize::MAX.unsigned_abs() / size_of::<Piece>() {
        return Err(Error::TooLarge);
    }
    // One scan at a time, then the inner output: a caller's base's streams are in `E`; a made base
    // is scanned holding all the chain may take, the rest given back (with a limit, one thread).
    let limited = lim.limited();
    #[cfg(all(test, feature = "std"))]
    crate::sync::seen_made("container", lim);
    let budget = if limited && lim.made() { lim.avail() } else { usize::MAX };
    let hold = lim.hold(if budget == usize::MAX { 0 } else { budget })?;
    let threads = crate::decode_cores();
    // Read on this thread and passed to the rebuilds' workers.
    let xz_memory = crate::asked_xz_memory();
    #[cfg(all(test, feature = "std"))]
    SEEN_XZ_MEMORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((std::thread::current().id(), xz_memory));
    let mut base_streams = streams_within(base, scan, if limited { 1 } else { threads }, None, skips, budget)?;
    // Where the base's streams are, for those the corrections guess from.
    let places: Vec<(usize, usize, bool, usize)> = base_streams.iter().map(|s| (s.start, s.len, s.kind.png(), s.plain.len())).collect();
    let (mut base_plain, ranges) = expanded(base, &mut base_streams).ok_or(Error::TooLarge)?;
    drop(base_streams);
    if budget != usize::MAX {
        // Kept: the expanded base, the places and ranges (48 bytes a stream), and the places
        // the rebuilds follow (48 more).
        hold.give(budget.saturating_sub(base_plain.capacity() + 96 * places.len()));
    }
    for &(k, kind, table) in remaps {
        let range = ranges.get(k).ok_or(Error::Corrupt)?.clone();
        // The stream remapped, copied out (its maps and tables taken while it is made).
        // Its tables inside that hold (beside it, the take of what the chain may still take
        // would wait for the copy's bytes this thread holds).
        let copy = hold.lim(0).take(range.len())?;
        let remapped = Maps::remap_from(kind, table, &base_plain[range.clone()], copy.lim(0))?;
        base_plain[range].copy_from_slice(&remapped);
    }
    // The body holds the manifest's plain bytes and corrections, plus the raw gaps
    // and tail copied to the output. Those raw bytes fit in new_len. Apply this bound
    // before reserving the body, keeping the scan limit even for a large manifest.
    let (_, max_plain) = limits(scan);
    let (plain_len, corrections_len) = manifest
        .iter()
        .try_fold((0usize, 0usize), |(plain, corrections), &(_, _, p, c)| {
            Some((plain.saturating_add(p), corrections.checked_add(c)?))
        })
        .ok_or(Error::Corrupt)?;
    // Preserve the inner decoder's validation order for small bodies (including
    // the call-site tables of an expanded base). Memory limits still apply.
    let body_limit = new_len.saturating_add(max_plain.min(plain_len.saturating_add(corrections_len))).max(64 << 10);
    // With streams expanded into it, the inner delta's base is one this layer made: what layers
    // inside find in it (the call-site layer's tables) is charged, not in `E`. Without, it is
    // this layer's own base, copied unchanged.
    let keep = hold.keeper().base_kept(places.is_empty());
    let body = crate::decode_one_mut(&mut base_plain, body, keep.lim(body_limit))?;
    let split = body
        .len()
        .checked_sub(corrections_len)
        .ok_or(Error::Corrupt)?;
    #[allow(clippy::disallowed_methods)] // one a manifest entry, held
    let mut pieces: Vec<Piece> = Vec::with_capacity(manifest.len());
    let (mut at, mut corrections_at) = (0usize, split);
    for &(gap, kind, plain, correction) in manifest {
        let raw = at..at.checked_add(gap).ok_or(Error::Corrupt)?;
        let plain = raw.end..raw.end.checked_add(plain).ok_or(Error::Corrupt)?;
        if plain.end > split {
            return Err(Error::Corrupt);
        }
        at = plain.end;
        let these = corrections_at..corrections_at + correction;
        corrections_at = these.end;
        #[allow(clippy::disallowed_methods)] // within the room made above: one a manifest entry
        pieces.push((raw, kind, plain, these));
    }
    #[cfg(ndelta_knobs)]
    count_decode((base.len(), new_len), &places, (&ranges, remaps), &pieces);
    for p in &pieces {
        if reserved(p.1, &body[p.3.clone()], new_len) {
            return Err(Error::UnsupportedVersion);
        }
    }
    let mut plain = 0usize;
    let followed: Vec<usize> = pieces.iter().filter_map(|p| {
        let stream = followed_stream(p.1, &body[p.3.clone()])?;
        plain = plain.saturating_add(p.2.len());
        Some(stream)
    }).collect();
    if !follows_within((&followed, plain), &|k| places.get(k).map_or(0, |p| p.1.saturating_add(p.3)), base.len()) {
        return Err(Error::TooLarge);
    }
    let (base_plain, ranges) = followed_plains(base_plain, ranges, &followed, remaps);
    let base_places = if followed.is_empty() { Vec::new() } else { own_places(&places, &ranges, &base_plain, remaps) };
    // What the body does not hold, the raw parts and the PNG chunks' framing (12 bytes a chunk),
    // fits in the declared length before any stream is rebuilt (review 2, finding 2: a piece of
    // 2^60 empty chunks asked for that much, and many pieces for the output limit each).
    let (mut raw_len, mut least) = (split - at, split - at);
    for p in &pieces {
        raw_len = raw_len.checked_add(p.0.len()).ok_or(Error::Corrupt)?;
        least = least
            .checked_add(p.0.len())
            .and_then(|s| s.checked_add(png_framing(p.1, &body[p.3.clone()], new_len)))
            .ok_or(Error::Corrupt)?;
    }
    if least > new_len {
        return Err(Error::Corrupt);
    }
    // The rebuilt streams: at most what the raw parts leave of the new data, with a memory
    // limit one at a time on one thread, each stopped once past what is left of it, so that
    // those done and the one growing (as much again, and once more for a PNG stream's framing
    // copies) take at most three times that. Each piece's tables are taken as it starts.
    let rebuilds = hold.lim(0).hold((new_len - raw_len).saturating_mul(3))?;
    let piece_lim = rebuilds.lim(0);
    let threads = if limited { 1 } else { threads };
    let budget = core::sync::atomic::AtomicUsize::new(new_len - raw_len);
    let streams = parallel_map(&pieces, threads, |&(_, kind, ref plain, ref these)| {
        use core::sync::atomic::Ordering::Relaxed;
        let left = budget.load(Relaxed);
        if left < kind.min_stream_len() {
            return Err(Error::Corrupt);
        }
        let (plain, these) = (&body[plain.clone()], &body[these.clone()]);
        // Its tables (too large for the limit: refused) while it is rebuilt.
        let out = piece_lim
            .take(piece_memory(kind, (plain.len(), left), these, &base_places))
            .and_then(|tables| rebuild_piece(kind, (plain, these), left, (base, &base_places), (threads, xz_memory), &tables))
            .inspect_err(|_| budget.store(0, Relaxed))?;
        let mut rem = budget.load(Relaxed);
        loop {
            let Some(next) = rem.checked_sub(out.len()) else {
                budget.store(0, Relaxed);
                return Err(Error::Corrupt);
            };
            match budget.compare_exchange_weak(rem, next, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(cur) => rem = cur,
            }
        }
        Ok(out)
    });
    drop(base_places);
    drop(base_plain);
    let streams = streams.into_iter().collect::<Result<Vec<_>, _>>()?;
    // The parts must add up to the declared length before that is reserved (a corrupt delta
    // may declare any length when no limit is set).
    let mut total = split - at;
    for ((raw, ..), stream) in pieces.iter().zip(&streams) {
        total = total.checked_add(raw.len()).and_then(|s| s.checked_add(stream.len())).ok_or(Error::Corrupt)?;
    }
    if total != new_len {
        return Err(Error::Corrupt);
    }
    assembled(body, &pieces, &streams, at..split, new_len)
}

/// [`assemble`], too large where the output is more than a `Vec` holds (32-bit targets: raw
/// parts and rebuilt streams past 2 GiB in all panicked with "capacity overflow"; council
/// round 14 sweep).
fn assembled(body: Vec<u8>, pieces: &[Piece], streams: &[Vec<u8>], tail: core::ops::Range<usize>, new_len: usize) -> Result<Vec<u8>, Error> {
    if new_len > isize::MAX.unsigned_abs() {
        return Err(Error::TooLarge);
    }
    Ok(assemble(body, pieces, streams, tail, new_len))
}

/// libzstd releases a zstd piece may name ([`ZSTD_VERSIONS`]).
pub(super) const ZSTD_RELEASES: u8 = 2;

/// The bytes a PNG piece's chunk framing takes (12 a chunk) as its own bytes `these` list the
/// chunks; 0 for other pieces, or where they do not parse (the rebuild refuses those).
fn png_framing(kind: Kind, these: &[u8], new_len: usize) -> usize {
    let mut pos = 0;
    if !kind.png() || (matches!(kind, Kind::FollowedPng) && read_varint_at(these, &mut pos).is_err()) {
        return 0;
    }
    read_idat_sizes(these, &mut pos, new_len / 12).map_or(0, |sizes| sizes.count().saturating_mul(12))
}

/// Whether a piece's own bytes `these` (in new data of `new_len` bytes) name a value kept for
/// later versions (FORMAT.md): a libzstd release, a corrections version or way of following, a
/// zlib tool or recipe flag this decoder does not know. Damaged bytes are left to the rebuild.
pub(super) fn reserved(kind: Kind, these: &[u8], new_len: usize) -> bool {
    // The base stream followed, and a PNG's chunk sizes and zlib header, come first.
    let mut pos = 0;
    let skipped = (!matches!(kind, Kind::Followed | Kind::FollowedPng | Kind::ZlibFollowed) || read_varint_at(these, &mut pos).is_ok())
        && (!kind.png() || read_idat_sizes(these, &mut pos, new_len / 12).is_ok());
    let Some(rest) = these.get(pos + if kind.png() { 2 } else { 0 }..).filter(|_| skipped) else {
        return false;
    };
    #[cfg(test)]
    trace_piece(kind, these, rest);
    match kind {
        Kind::Zstd => these.get(1).is_some_and(|&r| r >= ZSTD_RELEASES),
        Kind::Corrected | Kind::CorrectedPng | Kind::Followed | Kind::FollowedPng => match *rest {
            [2, way, ..] => way > 1,
            [version, ..] => version > 2,
            [] => false,
        },
        Kind::Zlib | Kind::ZlibPng | Kind::ZlibFollowed => {
            rest.get(1).is_some_and(|&b| b & 15 >= 14) || (kind != Kind::ZlibFollowed && rest.get(2).is_some_and(|&flags| flags > 1))
        }
        _ => false,
    }
}

/// Test builds: the values a piece's own bytes name ([`reserved`]'s), for the frozen corpus.
#[cfg(test)]
fn trace_piece(kind: Kind, these: &[u8], rest: &[u8]) {
    match kind {
        Kind::Zstd => {
            if let Some(&release) = these.get(1) {
                trace!("zstd release", u64::from(release));
            }
        }
        Kind::Corrected | Kind::CorrectedPng | Kind::Followed | Kind::FollowedPng => {
            if let Some(&version) = rest.first() {
                trace!("corrections version", u64::from(version));
            }
            if let [2, way, ..] = *rest {
                trace!("corrections way", u64::from(way));
            }
        }
        Kind::Zlib | Kind::ZlibPng | Kind::ZlibFollowed => {
            if let Some(&b) = rest.get(1) {
                trace!("zlib tool", if b & 15 >= 9 { u64::from(b & 15) } else { 0 });
            }
            if kind != Kind::ZlibFollowed
                && let Some(&flags) = rest.get(2)
            {
                trace!("zlib pieces", u64::from(flags));
            }
        }
        _ => {}
    }
}

/// The xz memory each container decode saw, and on which thread (tests).
#[cfg(all(test, feature = "std"))]
pub(crate) static SEEN_XZ_MEMORY: std::sync::Mutex<Vec<(std::thread::ThreadId, usize)>> = std::sync::Mutex::new(Vec::new());

/// The stream of a piece of kind `kind` rebuilt from its plain text and its own bytes (in new
/// data of `new_len` bytes; `base` and `places` for those that guess from or follow the base's),
/// what it takes beyond `tables` (its [`piece_memory`]) taken inside them.
fn rebuild_piece(
    kind: Kind,
    (plain, these): (&[u8], &[u8]),
    new_len: usize,
    (base, places): (&[u8], &[Place<'_>]),
    (threads, xz_memory): (usize, usize),
    tables: &crate::sync::Hold<'_>,
) -> Result<Vec<u8>, Error> {
    #[cfg(ndelta_knobs)]
    let start = std::time::Instant::now();
    let out = match kind {
        Kind::Xz => XzParams::read(these).ok().and_then(|p| xz_deflate(plain, p, threads, (xz_memory, new_len))).ok_or(Error::Corrupt),
        Kind::Zstd => zstd_deflate(plain, these, (threads, new_len)).ok_or(Error::Corrupt),
        _ => rebuild_stream(kind, plain, these, (new_len, threads), (base, places), tables),
    };
    #[cfg(ndelta_knobs)]
    time_piece(kind, plain, these, start);
    out
}

/// The tables rebuilding a piece of `kind` (`plain_len` bytes of plain text, its own bytes
/// `these`) takes beyond each thread's fixed state, as their size is the delta's choice: an xz or
/// zstd compressor's at its level, the corrections' tokens, a base stream's tokens as it is
/// inflated where it is followed ([`followed_memory`] after that), the listed exceptions or
/// chunk sizes.
#[inline(never)]
pub(super) fn piece_memory(kind: Kind, (plain_len, left): (usize, usize), these: &[u8], places: &[Place<'_>]) -> usize {
    let listed = these.len().saturating_mul(8);
    // `correct::rebuild_inner` reserves exact `Token` (6 B) capacity for at most
    // `min(plain_len + 1, left * 8 + 7)` tokens per block (each token emits >= 1 bit).
    let corrected_tokens = || plain_len.min(left.saturating_mul(8)).saturating_add(8).saturating_mul(6);
    match kind {
        #[cfg(feature = "xz")]
        Kind::Xz => XzParams::read(these).map_or(0, |p| ndelta_xz::encode_memory(plain_len, xz_tool_params(p), left)),
        #[cfg(feature = "zstd")]
        Kind::Zstd => these.first().and_then(|&level| ndelta_zstd::stream_memory(plain_len, i32::from(level))).unwrap_or(0),
        Kind::Corrected | Kind::CorrectedPng => listed.saturating_add(corrected_tokens()),
        Kind::Followed | Kind::FollowedPng | Kind::ZlibFollowed => {
            let place = read_varint_at(these, &mut 0).ok().and_then(|k| places.get(usize::try_from(k).ok()?));
            listed.saturating_add(place.map_or(0, |&(place, own)| follow_memory(place, own.is_some())))
        }
        _ => listed,
    }
}

/// The memory inflating a base stream at `(start, len, png, size)` to follow it takes: its
/// packed tokens (4 B/token growing by doubling: up to 12 B/token as they move; a token for each
/// byte of plain text, and for each empty stored block, 4 bytes at least), the plain text
/// inflated again unless `own` (up to 3x), and its compressed bytes (up to 3x; a PNG stream's
/// chunks joined from 16 bytes of index a chunk of 12 bytes or more, and copied: 5x).
pub(super) fn follow_memory((_, len, png, size): (usize, usize, bool, usize), own: bool) -> usize {
    let tokens = size.saturating_add(len / 4).saturating_add(1);
    tokens
        .saturating_mul(12)
        .saturating_add(len.saturating_mul(if png { 5 } else { 3 }))
        .saturating_add(if own { 0 } else { size.saturating_mul(3) })
}

/// The memory following a base stream `source` (its plain text and packed tokens, inflated)
/// takes from then on, rebuilding a piece of `kind` (`plain_len` bytes of plain text, at most
/// `left` bytes, its own bytes `these`): the tokens as they are held, their index (4 B/token) and
/// match table (by their count, as zlib's deflate or the corrections size it), the plain text
/// where it is not the expanded base's, and the stream's own tokens (zlib's deflate grows a
/// `Vec<Token>` of 6 B/token by doubling: up to 18 B a byte of plain text; the corrections
/// reserve theirs).
pub(super) fn followed_memory(kind: Kind, (plain, tokens): &(alloc::borrow::Cow<'_, [u8]>, Vec<u32>), (plain_len, left): (usize, usize), these: &[u8]) -> usize {
    let count = tokens.len();
    let slots = if kind == Kind::ZlibFollowed { count / 2 } else { count.min(1 << 23).saturating_mul(2) };
    let own = if kind == Kind::ZlibFollowed {
        plain_len.saturating_mul(18)
    } else {
        plain_len.min(left.saturating_mul(8)).saturating_add(8).saturating_mul(6)
    };
    let copy = if let alloc::borrow::Cow::Owned(p) = plain { p.capacity() } else { 0 };
    (tokens.capacity().saturating_add(count).saturating_mul(4))
        .saturating_add(4 << slots.next_power_of_two().trailing_zeros().clamp(10, 24))
        .saturating_add(copy)
        .saturating_add(own)
        .saturating_add(these.len().saturating_mul(8))
}

/// Research: a piece's rebuild time, for `piecetime` ([`research::take_pieces`]).
#[cfg(ndelta_knobs)]
fn time_piece(kind: Kind, plain: &[u8], these: &[u8], start: std::time::Instant) {
    let ns = start.elapsed().as_nanos();
    #[allow(clippy::disallowed_methods)] // research builds only: a record a piece, op or symbol traced
    research::PIECES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(alloc::format!("{kind:?} {} {} {ns}", plain.len(), these.len()));
}

/// Research (`NDT_DSTAT`): plain bytes deflated again by zlib's method at `level`, as `how`
/// (`zl` from the settings alone, `zf` following a base stream's tokens, `zfd` of those the
/// bytes deflated), or the match candidates deflating tried (`zls`, `zfs`).
#[cfg(ndelta_knobs)]
pub(super) fn count_deflate(how: &str, level: u8, plain: usize) {
    const LEVELS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    crate::tune::work::add(how, &[(LEVELS[usize::from(level.min(9))], plain as u64)]);
}

/// Research (`NDT_DSTAT`): a container decode's own work: the base's streams inflated (where
/// they are and their plain text), the new data's rebuilt, by kind, and the base's DEX and class
/// files renumbered.
#[cfg(ndelta_knobs)]
fn count_decode((base, new_len): (usize, usize), places: &[(usize, usize, bool, usize)], (ranges, remaps): (&[core::ops::Range<usize>], &[RemapTable<'_>]), pieces: &[Piece]) {
    let png: usize = places.iter().zip(ranges).filter(|(p, _)| p.2).map(|(_, r)| r.len()).sum();
    let mut counts = vec![
        ("decodes", 1),
        ("base", base as u64),
        ("out", new_len as u64),
        ("bstreams", places.len() as u64),
        ("bpacked", places.iter().map(|p| p.1).sum::<usize>() as u64),
        ("bplain", ranges.iter().map(core::ops::Range::len).sum::<usize>() as u64),
        ("bpng", png as u64),
    ];
    for (_, kind, plain, these) in pieces {
        let name = match kind {
            _ if kind.png() => "png",
            Kind::Xz => "xz",
            Kind::Zstd => "zstd",
            _ => "doc",
        };
        counts.extend([("pieces", 1), ("fixes", these.len() as u64), (name, plain.len() as u64)]);
    }
    for &(k, kind, _) in remaps {
        let name = if kind == CLASS_MAPS { "class" } else { "dex" };
        #[allow(clippy::disallowed_methods)] // research builds only: one a remap table
        counts.push((name, ranges.get(k).map_or(0, core::ops::Range::len) as u64));
    }
    crate::tune::work::add("cont", &counts);
}

/// Where a stream's raw bytes before it, plain text and rebuilding bytes are in a container
/// delta's decoded body.
type Piece = (core::ops::Range<usize>, Kind, core::ops::Range<usize>, core::ops::Range<usize>);

/// The new data: each piece's raw bytes and rebuilt stream in turn, then the body's `tail`. It
/// is written over `body` where every stream so far is no longer than its plain text (as nearly
/// always: one copy of the new data less at the peak), else to new memory.
pub(super) fn assemble(mut body: Vec<u8>, pieces: &[Piece], streams: &[Vec<u8>], tail: core::ops::Range<usize>, new_len: usize) -> Vec<u8> {
    // `slack`: how far the output written is behind where `body` is read.
    let mut slack = 0usize;
    let in_place = pieces.iter().zip(streams).all(|((_, _, plain, _), stream)| {
        (slack + plain.len()).checked_sub(stream.len()).map(|s| slack = s).is_some()
    });
    if in_place {
        let mut write = 0;
        for ((raw, ..), stream) in pieces.iter().zip(streams) {
            body.copy_within(raw.clone(), write);
            write += raw.len();
            body[write..write + stream.len()].copy_from_slice(stream);
            write += stream.len();
        }
        body.copy_within(tail, write);
        body.truncate(new_len);
        // The body held every stream's plain text: what is past the output is let go (an output
        // is charged its room, and a history keeps versions).
        body.shrink_to_fit();
        return body;
    }
    #[allow(clippy::disallowed_methods)] // the pieces held, copied: `new_len` in all (at most what a `Vec` holds, `assembled`)
    let mut out = Vec::with_capacity(new_len);
    for ((raw, ..), stream) in pieces.iter().zip(streams) {
        #[allow(clippy::disallowed_methods)] // within the room for `new_len`
        out.extend_from_slice(&body[raw.clone()]);
        #[allow(clippy::disallowed_methods)] // within the room for `new_len`
        out.extend_from_slice(stream);
    }
    #[allow(clippy::disallowed_methods)] // within the room for `new_len`
    out.extend_from_slice(&body[tail]);
    out
}

#[cfg(all(test, target_pointer_width = "32"))]
mod tests {
    use super::*;

    /// An output past what a `Vec` holds is too large (32-bit targets: 1.45 GiB of raw parts and
    /// a stream of 600 MiB longer than its plain text panicked with "capacity overflow";
    /// council round 14 sweep). 2.1 GiB of address space: run alone (`--ignored`).
    #[test]
    #[ignore = "2.1 GiB of address space: run alone"]
    fn outputs_past_what_a_vec_holds_are_too_large() {
        let (raw, stream) = (1485usize << 20, 600usize << 20);
        let pieces = [(0..raw, Kind::Deflate, raw..raw, raw..raw)];
        let out = assembled(alloc::vec![0; raw], &pieces, &[alloc::vec![0; stream]], raw..raw, raw + stream);
        assert_eq!(out.map(|o| o.len()), Err(Error::TooLarge));
    }

    /// A valid 64-bit container manifest whose entries' plain lengths sum to >= 4 GiB (each entry
    /// fitting in 32-bit `usize`) returns `Error::TooLarge`, not `Error::Corrupt`, on 32-bit
    /// targets (council round 18, Neon F4; council round 19, Astra B2).
    #[test]
    fn manifest_plain_sum_overflow_is_too_large_not_corrupt() {
        for &(entries, per_entry, body_len) in &[
            (3u64, 2_000_000_000u64, 6_000_000_000u64),
            (4u64, 1u64 << 30, 4u64 << 30),
        ] {
            let mut delta = alloc::vec![CONTAINER_SCAN_BYTE];
            // flags = Scan::ZLIB | Scan::BIG (4 GiB format plain limit), new_len = 100.
            write_varint(&mut delta, Scan::ZLIB | Scan::BIG);
            write_varint(&mut delta, 100);
            write_varint(&mut delta, entries);
            for _ in 0..entries {
                write_varint(&mut delta, 0);
                delta.push(3); // Kind::Zlib wire byte
                write_varint(&mut delta, per_entry);
                write_varint(&mut delta, 0);
            }
            // Inner core delta declaring body length >= 4 GiB (> u32::MAX).
            crate::segmented_header(&mut delta, 0, body_len);
            assert_eq!(decode(&[], &delta, crate::Lim::none(usize::MAX), &[]), Err(Error::TooLarge), "entries={entries}");
        }
    }
}
