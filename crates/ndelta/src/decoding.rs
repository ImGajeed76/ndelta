//! Decoding: a delta's layers by their first byte, a core delta's segments over threads, and
//! splices.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Whether `delta` starts with a container layer (version 3; versions 1 and 2, `0x10` and
/// `0x30`, are retired and refused as unsupported), for decoders built without the
/// `containers` feature, and [`describe`].
pub(crate) fn container_layer(delta: &[u8]) -> bool {
    delta.first() == Some(&0x40)
}

/// The scan flags of a container delta (the varint after its first byte) that need a feature
/// beyond `containers`, with its name, in the order [`inspect`] lists them: xz streams, zstd
/// frames, deflate streams rebuilt from corrections (or following a base stream). Known in every
/// build, as the layer byte is (the container's `Scan` reads the same bits).
pub(crate) const SCAN_NEEDS: [(u64, &str); 3] = [(1, "xz"), (64, "zstd"), (16 | 32, "corrections")];

/// The scan flags of the container delta `container` ([`SCAN_NEEDS`]), with xz's also where its
/// manifest names an xz stream without it (kind 1 needs no flag: version 2's streams came
/// without one), read in every build as the container's decoder reads its header (the flags,
/// the length, a count, then per stream its gap, kind byte, plain and corrections lengths); 0
/// where the flags do not read (the length's check, or the decoder, refuses that).
pub(crate) fn container_flags(container: &[u8]) -> u64 {
    let next = |pos: &mut usize| -> Option<u64> {
        let (value, used) = read_varint(container.get(*pos..)?).ok()?;
        *pos += used;
        Some(value)
    };
    let mut pos = 1;
    let Some(flags) = next(&mut pos) else { return 0 };
    let xz_stream = || -> Option<bool> {
        let mut pos = pos;
        next(&mut pos)?;
        for _ in 0..next(&mut pos)? {
            next(&mut pos)?;
            let kind = *container.get(pos)?;
            pos += 1;
            if kind == 1 {
                return Some(true);
            }
            next(&mut pos)?;
            next(&mut pos)?;
        }
        Some(false)
    };
    if xz_stream() == Some(true) { flags | 1 } else { flags }
}

/// The container delta after the maps of filter 5 (`inner`: after its filter number), read in
/// every build as the container layer's decoder reads them (a count, then each map's stream
/// index, kind byte and length before its bytes), for the features its scan names ([`inspect`]).
pub(crate) fn after_remaps(inner: &[u8]) -> Option<&[u8]> {
    let next = |pos: &mut usize| -> Option<u64> {
        let (value, used) = read_varint(inner.get(*pos..)?).ok()?;
        *pos += used;
        Some(value)
    };
    let mut pos = 0;
    for _ in 0..next(&mut pos)? {
        next(&mut pos)?;
        pos = pos.checked_add(1)?;
        let len = usize::try_from(next(&mut pos)?).ok()?;
        pos = pos.checked_add(len)?;
    }
    inner.get(pos..)
}

/// The data of a delta of a layer that transforms its inputs (fonts, base64), if it is one.
/// A `0x90` layer's frame refused: too large as such, corrupt otherwise (a frame cut short
/// is corrupt as well: the layer's frame is the rest of the delta).
#[cfg(feature = "zstd")]
pub(crate) fn zstd_error(e: ndelta_zstd::Error) -> Error {
    if e == ndelta_zstd::Error::TooLarge { Error::TooLarge } else { Error::Corrupt }
}

fn decode_transform_layer(base: &[u8], delta: &[u8], lim: Lim<'_>, spare: &mut codec::Spare) -> Option<Result<Vec<u8>, Error>> {
    trace!("tag", tag_of(delta));
    let _ = (base, lim, &spare);
    match *delta.first()? {
        #[cfg(feature = "fonts")]
        font::FONT_BYTE => Some(font::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "fonts"))]
        font::FONT_BYTE => Some(Err(Error::MissingFeature("fonts"))),
        #[cfg(feature = "base64")]
        BASE64_BYTE => Some(base64::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "base64"))]
        BASE64_BYTE => Some(Err(Error::MissingFeature("base64"))),
        #[cfg(feature = "zstd")]
        ZSTD_AFTER_BYTE => Some(decode_zstd_after(base, &delta[1..], lim)),
        #[cfg(not(feature = "zstd"))]
        ZSTD_AFTER_BYTE => Some(Err(Error::MissingFeature("zstd"))),
        #[cfg(feature = "words")]
        words::WORDS_BYTE => Some(words::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "words"))]
        words::WORDS_BYTE => Some(Err(Error::MissingFeature("words"))),
        _ => None,
    }
}

/// The content of a `0x90` layer's zstd frame, rebuilt after the base: the frame decodes after
/// a copy of the base, then the content is split off it (both held while it decodes).
#[cfg(feature = "zstd")]
fn decode_zstd_after(base: &[u8], frame: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let len = ndelta_zstd::after_size(frame).map_err(zstd_error)?;
    let len = usize::try_from(len).map_err(|_| Error::TooLarge)?;
    lim.output(len)?;
    let _held = lim.take(base.len().saturating_add(len))?;
    ndelta_zstd::decode_after(base, frame, lim.out).map_err(zstd_error)
}

/// A group of segments holding a changed archive entry (inner layout `LAYOUT_SEGMENTED`): the
/// base slice's length, then a delta of the group's bytes against `base[cursor..]` of that
/// length, a container-layer delta wherever the entry was expanded.
fn archive_entry(base: &[u8], body: &[u8], len: usize, cursor: usize, lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let (slice, used) = read_varint(body)?;
    let end = usize::try_from(slice)
        .ok()
        .and_then(|s| cursor.checked_add(s))
        .filter(|&e| e <= base.len())
        .ok_or(Error::Corrupt)?;
    layers::check_inner(layers::Kind::Archive, &body[used..])?;
    decode_one(&base[cursor..end], &body[used..], lim.with_out(len))
}

/// The literals a separated layout's body `body` of `len` bytes decodes before its copies (the
/// count its header gives, at most `len`; a fault is the decoder's to name), taken from `lim`.
fn literals<'a>(body: &[u8], len: usize, lim: Lim<'a>) -> Result<sync::Hold<'a>, Error> {
    let count = read_varint(body).map_or(0, |(header, _)| header >> codec::MODE_BITS);
    lim.take(usize::try_from(count).ok().filter(|&c| c <= len).unwrap_or(0))
}

/// Decodes one segment of `len` bytes coded in `layout` into `out`, which must take all of it.
fn decode_segment_into(base: &[u8], body: &[u8], (layout, len, cursor): (u64, usize, usize), out: &mut codec::Out<'_>, lim: Lim<'_>) -> Result<(), Error> {
    match layout {
        LAYOUT_INLINE => codec::decode_output(base, body, len, cursor, out, &mut codec::Spare::default()),
        LAYOUT_SEPARATED => {
            let _literals = literals(body, len, lim)?;
            codec::decode_separated_output(base, body, len, cursor, out, &mut codec::Spare::default())
        }
        LAYOUT_FAST => fast::decode_output(base, body, len, cursor, out),
        LAYOUT_SEGMENTED => {
            // The entry's output, held until it is in its place; its base a slice of this one.
            let hold = lim.hold(0)?;
            let keep = hold.keeper().base_kept(true);
            out.buf.extend_from_slice(&archive_entry(base, body, len, cursor, keep.lim(len))?);
            Ok(())
        }
        _ => Err(Error::Corrupt),
    }?;
    if out.written()? == len { Ok(()) } else { Err(Error::Corrupt) }
}

/// Decodes one segment of `len` bytes coded in `layout` into a [`codec::Output`] in the memory
/// of `buffer`, its long base copies left out as holes if `holes` (for a writer, which fills them
/// from `base`). Not inlined: each of its callers would take a copy of all the layouts' decoders.
#[cfg(feature = "std")]
#[inline(never)]
pub(crate) fn decode_segment_output(
    base: &[u8],
    body: &[u8],
    (layout, len, cursor): (u64, usize, usize),
    buffer: Vec<u8>,
    holes: bool,
    lim: Lim<'_>,
) -> Result<codec::Output, Error> {
    #[cfg(ndelta_knobs)]
    let t0 = std::time::Instant::now();
    let mut output = codec::Output::reusing(buffer, holes);
    codec::decode_in(&mut output, len, |out| decode_segment_into(base, body, (layout, len, cursor), out, lim))?;
    // Research (`NDT_SEGTIME=1`): each segment's layout, body and output bytes, decoding time
    // in nanoseconds and literal mode (8: none), what `segment_work` is fitted to, and with
    // `NDT_DSTAT=1` its decode counters (on one thread).
    #[cfg(ndelta_knobs)]
    if tune::get("SEGTIME", 0) == 1 {
        let mode = if layout == LAYOUT_SEPARATED { read_varint(body).map_or(9, |(h, _)| h & 7) } else { 8 };
        std::eprintln!("SEGTIME {layout} {} {len} {} {mode} {}", body.len(), t0.elapsed().as_nanos(), tune::work::take());
    }
    if output.len() == len { Ok(output) } else { Err(Error::Corrupt) }
}

/// Decodes the independent segments of a large delta in parallel, each straight into its place
/// in the output, in `out`'s memory (its contents are dropped).
fn decode_segmented(base: &[u8], data: &[u8], new_len: usize, mut out: Vec<u8>, lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let (segment, parts, read) = segment_entries(base.len(), data, new_len);
    out.clear();
    out.try_reserve_exact(new_len).map_err(|_| Error::TooLarge)?;
    #[allow(clippy::disallowed_methods)] // one a part read, held
    let mut places = Vec::with_capacity(parts.len());
    // Each place is prepared by the thread that decodes it (`codec::Out::start`).
    let mut rest = &mut out.spare_capacity_mut()[..new_len];
    for &(_, _, _, units) in &parts {
        let len = units.saturating_mul(segment).min(rest.len());
        let (place, after) = core::mem::take(&mut rest).split_at_mut(len);
        #[allow(clippy::disallowed_methods)] // within the room made above: one a part
        places.push(sync::Lock::new(Some(place)));
        rest = after;
    }
    let work = parts
        .iter()
        .fold(0u64, |acc, &(_, layout, body, units)| acc.saturating_add(segment_work(layout, body, units.saturating_mul(segment))));
    // Archive entries hold memory of their own: inside layers holding some, one at a time.
    let threads = if lim.holding() && parts.iter().any(|p| p.1 == LAYOUT_SEGMENTED) { 1 } else { decode_threads(parts.len(), (parts.len(), work)) };
    let done = parallel(parts.len(), threads, |k| {
        let (cursor, layout, body, _) = parts[k];
        let place = places[k].lock().take().ok_or(Error::Corrupt)?;
        let (at, len) = (place.as_ptr(), place.len());
        let mut out = codec::Out::plain(codec::Buf::new(place));
        decode_segment_into(base, body, (layout, len, cursor), &mut out, lim)?;
        assert!(out.buf.is_at(at), "decoded into the place given");
        Ok(())
    });
    drop(places);
    done.into_iter().collect::<Result<(), Error>>()?;
    read?;
    // The places cover `new_len` bytes (`segment_parts`) and each was decoded whole.
    if rest.is_empty() {
        #[allow(unsafe_code)]
        // SAFETY: every byte of the spare capacity below `new_len` is in one place, and each
        // place was written whole through its `Buf` (`decode_segment_into`).
        unsafe {
            out.set_len(new_len);
        }
        Ok(out)
    } else {
        Err(Error::Corrupt)
    }
}

/// [`decode_one`] changing `base` in place for a filter that can restore it (and restoring it).
#[cfg(any(feature = "std", feature = "containers"))]
pub(crate) fn decode_one_mut(base: &mut [u8], delta: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
        let (choice, inner) = filter::split(rest)?;
        if choice.filter == filter::MACHO_SIGNATURE {
            let (tables, inner) = signed_inner(inner)?;
            let mut out = decode_one_mut(base, inner, lim)?;
            codesign::fill(&mut out, &tables, lim.limited())?;
            return Ok(out);
        }
        if choice.filter == callsite::CALL_SITES {
            let (rows, inner) = call_sites_inner(inner)?;
            let mut out = decode_one_mut(base, inner, lim)?;
            callsite::fill(&mut out, base, rows, lim)?;
            return Ok(out);
        }
        if filter::in_place(choice.filter) && inner.first().is_some_and(|&b| is_core(b)) {
            #[cfg(ndelta_knobs)]
            let base_len = base.len();
            // The filter's scratch, held while the base is filtered: forward-only scratch (PE
            // unwind's dry pass) is given back once the base is rewritten, keeping only undo's
            // until `Filtered` drops.
            let forward = choice.scratch(base, lim, true);
            let undo = if forward > 0 { choice.scratch(base, lim, false) } else { 0 };
            let held = lim.hold(forward)?;
            // Where its tables hold (C20 sweep N3): then it is not left part rewritten.
            choice.holds(base, 0, true)?;
            choice.apply_held(base, 0, true);
            if forward > undo {
                held.give(forward - undo);
            }
            let filtered = Filtered::new(base, |base| choice.apply_held(base, 0, false), held.lim(lim.out));
            let out = decode_one(&filtered, inner, filtered.lim(lim.out));
            drop(filtered);
            drop(held);
            let mut out = out?;
            choice.apply_limited(&mut out, 1, false, lim)?;
            #[cfg(ndelta_knobs)]
            tune::work::add("filter", &[("bytes", (2 * base_len + out.len()) as u64)]);
            return Ok(out);
        }
    }
    decode_one(base, delta, lim)
}

/// The page hash tables of a delta of [`filter::MACHO_SIGNATURE`] and its inner delta, which
/// may be any other.
pub(crate) fn signed_inner(delta: &[u8]) -> Result<(Vec<codesign::Table>, &[u8]), Error> {
    let (tables, inner) = codesign::read(delta)?;
    layers::check_inner(layers::Kind::Signed, inner)?;
    Ok((tables, inner))
}

/// The parts of a delta of [`callsite::CALL_SITES`] ([`callsite::split`]), whose inner delta may be
/// any other but the code signature filter's or another of these (those come outside it).
pub(crate) fn call_sites_inner(delta: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let (rows, inner) = callsite::split(delta)?;
    layers::check_inner(layers::Kind::CallSites, inner)?;
    Ok((rows, inner))
}

/// [`decode_one_into`] of a delta of [`callsite::CALL_SITES`] after its filter number.
fn decode_call_sites(base: &[u8], delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare) -> Result<(), Error> {
    let (rows, inner) = call_sites_inner(delta)?;
    *out = codec::Output::plain(core::mem::take(&mut out.buf));
    decode_one_into(base, inner, lim, out, spare)?;
    callsite::fill(&mut out.buf, base, rows, lim)
}

/// The data a delta rebuilds from one earlier version.
pub(crate) fn decode_one(base: &[u8], delta: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    decode_one_output(base, delta, lim, false).map(|out| out.buf)
}

/// [`decode_one`] with the memory `spare` kept from earlier decodes.
pub(crate) fn decode_one_with(base: &[u8], delta: &[u8], lim: Lim<'_>, spare: &mut codec::Spare) -> Result<Vec<u8>, Error> {
    let mut out = codec::Output::plain(Vec::new());
    decode_one_into(base, delta, lim, &mut out, spare)?;
    Ok(out.buf)
}

/// [`decode_one`] as an [`codec::Output`], with holes for its long base copies if `holes` (for
/// a writer, which fills them from `base`).
pub(crate) fn decode_one_output(base: &[u8], delta: &[u8], lim: Lim<'_>, holes: bool) -> Result<codec::Output, Error> {
    let mut out = codec::Output::new(holes);
    decode_one_into(base, delta, lim, &mut out, &mut codec::Spare::default())?;
    Ok(out)
}

/// [`decode_one_output`] into `out`, whose buffer the plain layouts fill (its memory reused),
/// with the memory `spare` kept from earlier decodes.
pub(crate) fn decode_one_into(
    base: &[u8],
    delta: &[u8],
    lim: Lim<'_>,
    out: &mut codec::Output,
    spare: &mut codec::Spare,
) -> Result<(), Error> {
    if history::is_layer(delta) {
        return history::decode_into(&[Version::Data(base)], delta, lim, out, spare);
    }
    if let Some(data) = decode_transform_layer(base, delta, lim, spare) {
        return data.map(|data| *out = codec::Output::plain(data));
    }
    if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
        let (filtering, inner) = filter::split(rest)?;
        let choice = filtering.filter;
        if choice == filter::CONTAINER_REMAPS {
            #[cfg(feature = "containers")]
            {
                let (remaps, inner) = container::split_remaps(inner)?;
                return container::decode(base, inner, lim, &remaps).map(|data| *out = codec::Output::plain(data));
            }
            #[cfg(not(feature = "containers"))]
            return Err(Error::MissingFeature("containers"));
        }
        if choice == filter::MACHO_SIGNATURE {
            let (tables, inner) = signed_inner(inner)?;
            *out = codec::Output::plain(core::mem::take(&mut out.buf));
            decode_one_into(base, inner, lim, out, spare)?;
            codesign::fill(&mut out.buf, &tables, lim.limited())?;
            return Ok(());
        }
        if choice == callsite::CALL_SITES {
            return decode_call_sites(base, inner, lim, out, spare);
        }
        if choice == filter::DEX_OFFSETS {
            let (len, used) = read_varint(inner)?;
            // A length past the address space is corrupt (32-bit targets); a 64-bit decoder reads
            // on and finds the delta truncated, whatever the length (FORMAT.md, "Errors").
            let end = usize::try_from(len).map_err(|_| Error::Corrupt)?.saturating_add(used);
            let table = inner.get(used..end).ok_or(Error::Truncated)?;
            // The remapped copy of the base (and the remap's tables while it is made).
            let hold = lim.hold(base.len())?;
            let remapped = dex::remap_from(table, base, hold.lim(0))?;
            let inner = core_inner(&inner[end..])?;
            let data = decode_one_with(&remapped, inner, hold.lim(lim.out), spare)?;
            *out = codec::Output::plain(data);
            return Ok(());
        }
        core_inner(inner)?;
        *out = codec::Output::plain(core::mem::take(&mut out.buf));
        // The filtered copy of the base and its scratch while filtering.
        {
            let hold = lim.hold(base.len())?;
            let mut filtered = base.to_vec();
            filtering.apply_limited(&mut filtered, 0, true, hold.lim(0))?;
            decode_one_into(&filtered, inner, hold.lim(lim.out), out, spare)?;
        }
        filtering.apply_limited(&mut out.buf, 1, false, lim)?;
        #[cfg(ndelta_knobs)]
        tune::work::add("filter", &[("bytes", (base.len() + out.buf.len()) as u64)]);
        return Ok(());
    }
    if delta.first() == Some(&raw::RAW_BYTE) {
        return raw::decode(base, delta, lim).map(|data| *out = codec::Output::plain(data));
    }
    if delta.first() == Some(&raw::SEGMENTED_BYTE) {
        return raw::decode_segmented(base, delta, lim).map(|data| *out = codec::Output::plain(data));
    }
    #[cfg(feature = "containers")]
    if container::is_layer(delta) {
        return container::decode(base, delta, lim, &[]).map(|data| *out = codec::Output::plain(data));
    }
    #[cfg(not(feature = "containers"))]
    if container_layer(delta) {
        return Err(Error::MissingFeature("containers"));
    }
    let delta = versioned(delta)?;
    if delta.first().is_some_and(|&b| b & 1 == 1) {
        let buf = core::mem::take(&mut out.buf);
        return decode_splice(base, delta, lim, buf).map(|data| *out = codec::Output::plain(data));
    }
    let (head, used) = read_varint(delta)?;
    let (layout, zigzag) = parse_header(head);
    trace!("layout", layout);
    let new_len = len_after(base.len(), zigzag)?;
    lim.output(new_len)?;
    #[cfg(ndelta_knobs)]
    let t0 = std::time::Instant::now();
    let body = &delta[used..];
    let _literals = if layout == LAYOUT_SEPARATED { Some(literals(body, new_len, lim)?) } else { None };
    let done = match layout {
        LAYOUT_SEGMENTED => {
            decode_segmented(base, body, new_len, core::mem::take(&mut out.buf), lim).map(|data| *out = codec::Output::plain(data))
        }
        _ => codec::decode_in(out, new_len, |o| match layout {
            LAYOUT_INLINE => codec::decode_output(base, body, new_len, 0, o, spare),
            LAYOUT_SEPARATED => codec::decode_separated_output(base, body, new_len, 0, o, spare),
            LAYOUT_FAST => fast::decode_output(base, body, new_len, 0, o),
            _ => Err(Error::Corrupt),
        }),
    };
    // Research (`NDT_SEGTIME=1`): a delta coded as one stream, as `decode_segment_output` prints its
    // segments (`SEGTIME1`).
    #[cfg(ndelta_knobs)]
    if tune::get("SEGTIME", 0) == 1 && layout != LAYOUT_SEGMENTED {
        let body = &delta[used..];
        let mode = if layout == LAYOUT_SEPARATED { read_varint(body).map_or(9, |(h, _)| h & 7) } else { 8 };
        std::eprintln!("SEGTIME1 {layout} {} {new_len} {} {mode}", body.len(), t0.elapsed().as_nanos());
    }
    done.and_then(|()| if out.len() == new_len { Ok(()) } else { Err(Error::Corrupt) })
}

/// The kind of delta `delta` is, by its first byte (test builds' [`trace`]): 1 a splice, 2 a
/// coded delta, 4 a history reference, else the byte.
#[cfg(test)]
fn tag_of(delta: &[u8]) -> u64 {
    match delta.first().copied().unwrap_or(0) {
        b if b & 1 == 1 => 1,
        b if b & 3 == 2 => 2,
        b if b & 7 == 4 => 4,
        b => u64::from(b),
    }
}

/// The data a splice delta (after its version byte) rebuilds, in `out` (emptied).
fn decode_splice(base: &[u8], delta: &[u8], lim: Lim<'_>, mut out: Vec<u8>) -> Result<Vec<u8>, Error> {
    let (prefix, removed, header, count) = splice_header(base.len(), delta)?;
    // The length the header declares against the limit first, as decoded_len reads it (a stream
    // decoder checks it before it reads on).
    let new_len = (base.len() - removed).checked_add(count).ok_or(Error::Corrupt)?;
    lim.output(new_len)?;
    let rest = delta.get(header..).ok_or(Error::Truncated)?;
    let inserted = rest.get(..count).ok_or(Error::Truncated)?;
    if rest.len() > count {
        return Err(Error::Corrupt);
    }
    // The prefix is the longest common one, and a replacement's last bytes differ (FORMAT.md,
    // "Header"); `next`, the new data's byte after the prefix, is `None` where it ends there.
    let next = inserted.first().or_else(|| base.get(prefix + removed));
    if (prefix < base.len() && next == Some(&base[prefix])) || (removed > 0 && inserted.last() == Some(&base[prefix + removed - 1])) {
        return Err(Error::Corrupt);
    }
    out.clear();
    // Too large past what a `Vec` holds (32-bit targets: a base and inserted bytes past 2 GiB
    // panicked with "capacity overflow"; council round 14 sweep) or the system gives.
    out.try_reserve_exact(new_len).map_err(|_| Error::TooLarge)?;
    #[allow(clippy::disallowed_methods)] // within the room just made: `new_len` in all
    {
        out.extend_from_slice(&base[..prefix]);
        out.extend_from_slice(inserted);
        out.extend_from_slice(&base[prefix + removed..]);
    }
    Ok(out)
}

#[cfg(all(test, target_pointer_width = "32"))]
mod tests {
    use super::*;

    /// A splice whose output passes what a `Vec` holds is too large (32-bit targets: a base of
    /// 1.45 GiB and 600 MiB inserted panicked with "capacity overflow"; council round 14
    /// sweep). 2.1 GiB of address space: run alone (`--ignored`).
    #[test]
    #[ignore = "2.1 GiB of address space: run alone"]
    fn splices_past_what_a_vec_holds_are_too_large() {
        let delta = splice(&[], &alloc::vec![0; 600 << 20], 0, 0);
        let base = alloc::vec![0; 1485 << 20];
        assert_eq!(decode_splice(&base, &delta, Lim::none(usize::MAX), Vec::new()).map(|d| d.len()), Err(Error::TooLarge));
    }
}
