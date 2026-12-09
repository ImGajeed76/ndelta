//! The delta's framing (FORMAT.md): versions and first bytes, varints, the core header and its
//! layouts, splices, and the entries of a segmented body.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Whether a delta is a core one (no layer): its first byte starts the header, a splice's
/// (lowest bit set) or a coded delta's (lowest bits `10`). Layers and the history have first
/// bytes with the lowest two bits clear.
pub(crate) const fn is_core(first: u8) -> bool {
    first & 1 == 1 || first & 3 == 2
}

/// `inner`, the delta a layer that wraps core deltas only wraps (an ordinary filter, filter 10,
/// the word layer, filter 14's rows), if it is a core delta: none at all is a delta cut short
/// (truncated: its first byte is read past the end), another first byte the grammar's (corrupt).
pub(crate) fn core_inner(inner: &[u8]) -> Result<&[u8], Error> {
    match inner.first() {
        Some(&b) if is_core(b) => Ok(inner),
        Some(_) => Err(Error::Corrupt),
        None => Err(Error::Truncated),
    }
}

/// The delta, if it is a core one. A checked delta here (inside a layer, or inside a checked
/// delta) is corrupt: only a whole delta may carry a check value.
pub(crate) fn versioned(delta: &[u8]) -> Result<&[u8], Error> {
    let &first = delta.first().ok_or(Error::Truncated)?;
    if first == check::CHECK_BYTE {
        return Err(Error::Corrupt);
    }
    if !is_core(first) {
        return Err(Error::UnsupportedVersion);
    }
    Ok(delta)
}

#[allow(clippy::disallowed_methods)] // ten bytes a value at most (its callers' counts are theirs to bound)
pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(value as u8);
}

/// A varint (FORMAT.md, "Varints"): data ending inside one is truncated; one of more than 10
/// bytes, past 64 bits (a 10th byte above 1) or not minimal (a last byte of 0 after others),
/// corrupt. Out of line: it is called in many places, and inlined everywhere it took kilobytes
/// of the decoder (level 0's operations loops read short ones inline).
#[inline(never)]
pub(crate) fn read_varint(data: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return if (i > 0 && byte == 0) || (i == 9 && byte > 1) { Err(Error::Corrupt) } else { Ok((value, i + 1)) };
        }
    }
    Err(if data.len() < 10 { Error::Truncated } else { Error::Corrupt })
}

/// Low bits of a coded delta's header.
const CODED: u64 = 0b10;

/// Splice kinds, the two bits after a splice's first (set) bit: a region replaced at a prefix;
/// an insertion or removal at a prefix; at the end; at the start.
const SPLICE_REPLACE: u64 = 0;
const SPLICE_AT: u64 = 1;
const SPLICE_AT_END: u64 = 2;
const SPLICE_AT_START: u64 = 3;
/// Exp-Golomb parameter of a splice's removed count (less one): on 1,582 single-region edits of
/// git histories (rails, rust-analyzer, tokio) headers took 4.29 / 4.25 / 4.20 bytes with 0 / 1 / 2.
pub(crate) const SPLICE_REMOVED_K: u32 = 2;

/// Bits written least significant first.
struct Bits {
    out: Vec<u8>,
    used: u32,
}

impl Bits {
    #[allow(clippy::disallowed_methods)] // a splice's header: a few bytes
    fn put(&mut self, value: u64, count: u32) {
        for k in 0..count {
            if self.used.is_multiple_of(8) {
                self.out.push(0);
            }
            #[allow(clippy::cast_possible_truncation)]
            let bit = ((value >> k) & 1) as u8;
            *self.out.last_mut().expect("pushed") |= bit << (self.used % 8);
            self.used += 1;
        }
    }

    /// Exp-Golomb code of `value` with parameter `k`.
    fn exp_golomb(&mut self, value: u64, k: u32) {
        let q = (value >> k) + 1;
        let n = q.ilog2();
        self.put(0, n);
        self.put(1, 1);
        self.put(q, n);
        self.put(value, k);
    }
}

/// Reads bits least significant first.
pub(crate) struct BitReader<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) at: usize,
}

impl BitReader<'_> {
    fn get(&mut self, count: u32) -> Result<u64, Error> {
        let mut value = 0;
        for k in 0..count {
            let byte = self.data.get(self.at / 8).ok_or(Error::Truncated)?;
            value |= u64::from(byte >> (self.at % 8) & 1) << k;
            self.at += 1;
        }
        Ok(value)
    }

    pub(crate) fn exp_golomb(&mut self, k: u32) -> Result<u64, Error> {
        let mut n = 0;
        while self.get(1)? == 0 {
            n += 1;
            if n > 62 {
                return Err(Error::Corrupt);
            }
        }
        let q = (1u64 << n) | self.get(n)?;
        // A value past 64 bits is corrupt (it wrapped: a count of 0).
        let high = (q - 1).checked_mul(1 << k).ok_or(Error::Corrupt)?;
        Ok(high | self.get(k)?)
    }

    /// Bytes read, the last one partly.
    pub(crate) fn bytes(&self) -> usize {
        self.at.div_ceil(8)
    }
}

/// Bits that hold any position in data of `len` bytes (0 to `len`).
fn position_bits(len: usize) -> u32 {
    usize::BITS - len.leading_zeros()
}

/// A splice's prefix, removed count and header length (after the version byte), from its header
/// bits: the first bit set, the kind, for kinds but a replacement whether it removes (else it
/// inserts), the prefix in `position_bits(base_len)` bits where the kind has one, the removed
/// count less one (Exp-Golomb) where something is removed, the inserted count (Exp-Golomb)
/// where something may be inserted; then padding to the byte and the inserted bytes, which
/// must end the delta (so a cut delta is refused, not decoded short).
pub(crate) fn splice_header(base_len: usize, delta: &[u8]) -> Result<(usize, usize, usize, usize), Error> {
    let mut bits = BitReader { data: delta, at: 1 };
    let kind = bits.get(2)?;
    let cuts = kind == SPLICE_REPLACE || bits.get(1)? == 1;
    trace!("splice", kind << 1 | u64::from(cuts));
    let prefix = if matches!(kind, SPLICE_REPLACE | SPLICE_AT) {
        usize::try_from(bits.get(position_bits(base_len))?).map_err(|_| Error::Corrupt)?
    } else {
        0
    };
    let removed = if cuts {
        usize::try_from(bits.exp_golomb(SPLICE_REMOVED_K)?)
            .ok()
            .and_then(|r| r.checked_add(1))
            .ok_or(Error::Corrupt)?
    } else {
        0
    };
    let prefix = match kind {
        SPLICE_AT_END => base_len.checked_sub(removed).ok_or(Error::Corrupt)?,
        _ => prefix,
    };
    prefix.checked_add(removed).filter(|&end| end <= base_len).ok_or(Error::Corrupt)?;
    let inserted = if kind == SPLICE_REPLACE || !cuts {
        usize::try_from(bits.exp_golomb(SPLICE_REMOVED_K)?).map_err(|_| Error::Corrupt)?
    } else {
        0
    };
    // The padding bits after the header are 0, and the kind is the one the counts call for
    // (FORMAT.md, "Header").
    let padded = bits.at.is_multiple_of(8) || delta[bits.at / 8] >> (bits.at % 8) == 0;
    let stays = base_len - prefix - removed;
    let kind_ok = match kind {
        SPLICE_REPLACE => inserted > 0,
        SPLICE_AT_END => true,
        _ => stays > 0 && (cuts || inserted > 0) && (kind == SPLICE_AT_START || prefix > 0),
    };
    if !(padded && kind_ok) {
        return Err(Error::Corrupt);
    }
    Ok((prefix, removed, bits.bytes(), inserted))
}

/// Inserted bytes up to this length are always sent as a splice without trying the coder: on
/// the text sample and deltabench text pairs the coder never beat the splice there.
pub(crate) const SPLICE_ALWAYS: usize = 8;

/// A coded delta this much larger than the changed region falls back to a plain splice.
pub(crate) const STORED_MARGIN: usize = 16;
/// Above this length a splice is not even considered.
pub(crate) const SPLICE_MAX: usize = 4096;

/// Bases at least this large are first indexed only around the edits.
pub(crate) const LAZY_INDEX_MIN_BASE: usize = 64 << 10;

/// A delta this small from the near index is kept: indexing the rest of the base could save
/// at most these few bytes.
pub(crate) const LAZY_INDEX_ACCEPT: usize = 64;

/// Edits inserting more than this skip the near index: changelogs that prepend 100 KB of
/// new text parsed twice for nothing, while moves of a few KB still often code as nearby
/// copies.
pub(crate) const LAZY_INDEX_MAX_INSERTED: usize = 32 << 10;

/// Layouts of a coded delta.
pub(crate) const LAYOUT_INLINE: u64 = 0;
pub(crate) const LAYOUT_SEPARATED: u64 = 1;
pub(crate) const LAYOUT_SEGMENTED: u64 = 2;
pub(crate) const LAYOUT_FAST: u64 = 3;

/// Segments of a large delta cover at least `1 << MIN_SEGMENT_LOG` bytes of new data each:
/// small enough to keep all threads busy from 4 MiB up, and each segment picks its own
/// layout, which suits files that mix code, data and text.
pub(crate) const MIN_SEGMENT_LOG: u32 = 21;

/// Text is coded as one stream instead of segments when that is smaller by `1/JOIN_MARGIN`.
pub(crate) const JOIN_MARGIN: usize = 100;

/// The same for binary data, whose parse is slower and gains from more threads.
pub(crate) const MIN_BINARY_SEGMENT_LOG: u32 = 20;

/// Whether the encoder codes `len` bytes as one stream where it pays: on 32-bit targets only up
/// to what its tables hold. They take at most 48 bytes a byte (the fast layout's items,
/// `fast::write_ops`: five an operation and one a literal, 8 bytes each, and an operation covers
/// a byte at least), so past `isize::MAX / 48` (44 MB) they could ask for more than a `Vec` holds
/// ("capacity overflow": 300 MB of text at level 3, C20 sweep N11; the parse's operations at
/// levels 5-6, N12). Longer data is coded in segments of at most `1 << HELD_SEGMENT_LOG` bytes
/// and never joined. 64-bit targets hold any stream: nothing changes there.
pub(crate) const fn stream_held(len: usize) -> bool {
    usize::BITS > 32 || len <= isize::MAX as usize / 48
}

/// The largest segment where a stream is not held ([`stream_held`]): 32 MiB on 32-bit targets.
pub(crate) const HELD_SEGMENT_LOG: u32 = (isize::MAX as usize / 48).ilog2();

pub(crate) fn size_diff(base: &[u8], new: &[u8]) -> u64 {
    size_diff_of(base.len() as u64, new.len() as u64)
}

fn size_diff_of(base_len: u64, new_len: u64) -> u64 {
    let diff = i128::from(new_len) - i128::from(base_len);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let zigzag = ((diff << 1) ^ (diff >> 127)) as u64;
    zigzag
}

/// Header of a coded delta: size difference, a two-bit layout and the low bits `10`.
pub(crate) fn coded_header(out: &mut Vec<u8>, base: &[u8], new: &[u8], layout: u64) {
    write_varint(out, (size_diff(base, new) << 4) | (layout << 2) | CODED);
}

/// Header of a segmented delta of `new_len` bytes against a base of `base_len`.
#[cfg(feature = "std")]
pub(crate) fn segmented_header(out: &mut Vec<u8>, base_len: u64, new_len: u64) {
    write_varint(
        out,
        (size_diff_of(base_len, new_len) << 4) | (LAYOUT_SEGMENTED << 2) | CODED,
    );
}

/// Layout and size difference from a coded delta's header value.
pub(crate) const fn parse_header(head: u64) -> (u64, u64) {
    ((head >> 2) & 3, head >> 4)
}

/// Encodes a single replaced region: everything outside it is unchanged. Bit-packed header
/// ([`splice_header`]); 1,582 single-region edits of git histories: 4.20 header bytes each, 5.15
/// with varint fields.
pub(crate) fn splice(base: &[u8], new: &[u8], prefix: usize, suffix: usize) -> Vec<u8> {
    let removed = base.len() - prefix - suffix;
    let inserted = &new[prefix..new.len() - suffix];
    #[allow(clippy::disallowed_methods)] // encoder: the inserted bytes, held, and a header
    let mut bits = Bits { out: Vec::with_capacity(inserted.len() + 16), used: 0 };
    bits.put(1, 1);
    if removed > 0 && !inserted.is_empty() {
        bits.put(SPLICE_REPLACE, 2);
        bits.put(prefix as u64, position_bits(base.len()));
    } else {
        let kind = if suffix == 0 {
            SPLICE_AT_END
        } else if prefix == 0 {
            SPLICE_AT_START
        } else {
            SPLICE_AT
        };
        bits.put(kind, 2);
        bits.put(u64::from(removed > 0), 1);
        if kind == SPLICE_AT {
            bits.put(prefix as u64, position_bits(base.len()));
        }
    }
    if removed > 0 {
        bits.exp_golomb(removed as u64 - 1, SPLICE_REMOVED_K);
    }
    if removed == 0 || !inserted.is_empty() {
        bits.exp_golomb(inserted.len() as u64, SPLICE_REMOVED_K);
    }
    let mut out = bits.out;
    #[allow(clippy::disallowed_methods)] // the inserted bytes: within the room made above
    out.extend_from_slice(inserted);
    out
}

/// [`decoded_len`] of a delta without a check value: a layer's inner delta, which never has one.
pub(crate) fn inner_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    // With the base's length every layer gives the length it rebuilds.
    headers_len(Some(base_len), delta).map(Option::unwrap_or_default)
}

/// [`inner_len`] where the base's length is known (`Some`), else (a history layer's inner delta,
/// against another version: [`inspect`]) the headers checked as far as they read without it, and
/// no length.
pub(crate) fn headers_len(base_len: Option<usize>, mut delta: &[u8]) -> Result<Option<usize>, Error> {
    // A loop over the layers that wrap another delta (filters 8 and 14, the history layer), each
    // inner delta checked as its decoder checks it ([`layers::check_inner`]).
    loop {
        if delta.first() == Some(&font::FONT_BYTE) {
            #[cfg(feature = "fonts")]
            return font::decoded_len(delta).map(Some);
            #[cfg(not(feature = "fonts"))]
            return Err(Error::MissingFeature("fonts"));
        }
        if delta.first() == Some(&words::WORDS_BYTE) {
            #[cfg(feature = "words")]
            {
                // Its inner delta is a core delta, as its decoder requires; without the base
                // (below a history layer) its header is read, which needs none.
                let inner = core_inner(words::inner(delta)?)?;
                return match base_len {
                    Some(base_len) => words::decoded_len(base_len, delta).map(Some),
                    None => core_len_of(None, inner),
                };
            }
            #[cfg(not(feature = "words"))]
            return Err(Error::MissingFeature("words"));
        }
        if delta.first() == Some(&BASE64_BYTE) {
            #[cfg(feature = "base64")]
            return base64::decoded_len(delta).map(Some);
            #[cfg(not(feature = "base64"))]
            return Err(Error::MissingFeature("base64"));
        }
        if delta.first() == Some(&ZSTD_AFTER_BYTE) {
            #[cfg(feature = "zstd")]
            return ndelta_zstd::after_size(&delta[1..])
                .map_err(zstd_error)
                // Past the address space (32-bit targets): too large here.
                .and_then(|len| usize::try_from(len).map_err(|_| Error::TooLarge))
                .map(Some);
            #[cfg(not(feature = "zstd"))]
            return Err(Error::MissingFeature("zstd"));
        }
        if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
            let (choice, inner) = filter::split(rest)?;
            match choice.filter {
                filter::CONTAINER_REMAPS => {
                    #[cfg(feature = "containers")]
                    return container::decoded_len(container::split_remaps(inner)?.1).map(Some);
                    #[cfg(not(feature = "containers"))]
                    return Err(Error::MissingFeature("containers"));
                }
                filter::MACHO_SIGNATURE | callsite::CALL_SITES => delta = filter_inner(choice.filter, inner)?,
                f => return core_len_of(base_len, versioned(filter_inner(f, inner)?)?),
            }
            continue;
        }
        if history::is_layer(delta) {
            let (back, inner) = history::refs(delta)?;
            match back[..] {
                [1] => delta = inner,
                _ => return Err(Error::NeedsEarlier(*back.last().unwrap_or(&1))),
            }
            continue;
        }
        if matches!(delta.first(), Some(&(raw::RAW_BYTE | raw::SEGMENTED_BYTE))) {
            return match base_len {
                Some(base_len) => raw::decoded_len(base_len, delta).map(Some),
                None => raw::size_diff(delta).map(|_| None),
            };
        }
        #[cfg(feature = "containers")]
        if container::is_layer(delta) {
            return container::decoded_len(delta).map(Some);
        }
        #[cfg(not(feature = "containers"))]
        if container_layer(delta) {
            return Err(Error::MissingFeature("containers"));
        }
        return core_len_of(base_len, versioned(delta)?);
    }
}

/// The delta a filter's delta `inner` (after its filter number `filter`, not 5) wraps, checked as
/// its decoder checks it: filters 8 and 14 any delta the layer grammar allows
/// ([`layers::check_inner`]), the others (after filter 10's maps) a core delta.
pub(crate) fn filter_inner(filter: u64, inner: &[u8]) -> Result<&[u8], Error> {
    let inner = match filter {
        filter::MACHO_SIGNATURE => return Ok(signed_inner(inner)?.1),
        callsite::CALL_SITES => return Ok(call_sites_inner(inner)?.1),
        filter::DEX_OFFSETS => {
            let (len, used) = read_varint(inner)?;
            let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
            inner.get(used.saturating_add(len)..).ok_or(Error::Truncated)?
        }
        _ => inner,
    };
    core_inner(inner)
}

/// [`decoded_len`] of a core delta.
pub(crate) fn core_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    if delta.first().is_some_and(|&b| b & 1 == 1) {
        let (_, removed, _, inserted) = splice_header(base_len, delta)?;
        return (base_len - removed).checked_add(inserted).ok_or(Error::Corrupt);
    }
    let (head, _) = read_varint(delta)?;
    len_after(base_len, parse_header(head).1)
}

/// [`core_len`] where the base's length is known, else ([`headers_len`]) a coded delta's header
/// read (a splice's fields are sized by the base's length: not read).
fn core_len_of(base_len: Option<usize>, delta: &[u8]) -> Result<Option<usize>, Error> {
    match base_len {
        Some(base_len) => core_len(base_len, delta).map(Some),
        None if delta.first().is_some_and(|&b| b & 1 == 1) => Ok(None),
        None => read_varint(delta).map(|_| None),
    }
}

/// The length of the data a delta rebuilds from `base_len` bytes, where it says its size
/// difference is `zigzag` ([`size_diff_of`]).
pub(crate) fn len_after(base_len: usize, zigzag: u64) -> Result<usize, Error> {
    let diff = i128::from(zigzag >> 1) ^ -i128::from(zigzag & 1);
    let len = i128::try_from(base_len).map_err(|_| Error::Corrupt)? + diff;
    if len < 0 {
        return Err(Error::Corrupt);
    }
    // Beyond the address space (32-bit targets): too large here.
    usize::try_from(len).map_err(|_| Error::TooLarge)
}

/// First byte of a delta of the base64 layer (decoders without the `base64` feature refuse it).
pub(crate) const BASE64_BYTE: u8 = 0x70;

/// First byte of a delta that is one zstd frame of the new data compressed after the base
/// (its matches reach into the base, as `zstd --patch-from` writes; see [`zstd_after`]).
pub(crate) const ZSTD_AFTER_BYTE: u8 = 0x90;

pub(crate) fn layout_code(layout: encode::Layout) -> u64 {
    match layout {
        encode::Layout::Inline => LAYOUT_INLINE,
        encode::Layout::Separated => LAYOUT_SEPARATED,
        encode::Layout::Fast => LAYOUT_FAST,
    }
}

/// The segments of an archive entry's group ([`archive_entry`]) whose delta is a plain
/// segmented one, each as (cursor, layout, body, bytes it rebuilds) against `base[slice]`,
/// with that slice: a streaming decoder decodes and writes them in order, rather than the
/// entry whole first (a 1.7 GB tar in a zip took as much memory again, then waited to be
/// written). `None` for other groups (such as container layers), which are decoded whole.
#[cfg(feature = "std")]
pub(crate) fn archive_segments(base_len: usize, body: &[u8], len: usize, cursor: usize) -> Option<(core::ops::Range<usize>, Vec<Part<'_>>)> {
    let (slice, used) = read_varint(body).ok()?;
    let end = usize::try_from(slice).ok().and_then(|s| cursor.checked_add(s)).filter(|&e| e <= base_len)?;
    let delta = &body[used..];
    if delta.first()? & 3 != 0b10 || layers::check_inner(layers::Kind::Archive, delta).is_err() {
        return None;
    }
    let (head, used) = read_varint(delta).ok()?;
    let (layout, zigzag) = parse_header(head);
    if layout != LAYOUT_SEGMENTED || len_after(end - cursor, zigzag).ok()? != len {
        return None;
    }
    let (segment, parts) = segment_parts(end - cursor, &delta[used..], len).ok()?;
    let mut at = 0;
    let parts = parts
        .into_iter()
        .map(|(cursor, layout, body, units)| {
            let bytes = units.saturating_mul(segment).min(len - at);
            at += bytes;
            (cursor, layout, body, bytes)
        })
        .collect();
    Some((cursor..end, parts))
}

/// Whether a group of `units` segments with inner layout `layout` is valid: a group of one of
/// the coding layouts covers at least two segments; an archive entry at least one.
pub(crate) fn group_valid(units: usize, layout: u64) -> bool {
    match layout {
        LAYOUT_INLINE | LAYOUT_SEPARATED | LAYOUT_FAST => units >= 2,
        LAYOUT_SEGMENTED => units >= 1,
        _ => false,
    }
}

/// A segment of a segmented delta: where its base cursor starts, its layout, its body and how
/// many segments it covers.
pub(crate) type Part<'a> = (usize, u64, &'a [u8], usize);

/// The segment size and the segments of a segmented delta's body `data` (after its header) for
/// `new_len` bytes from a `base_len`-byte base.
pub(crate) fn segment_parts(base_len: usize, data: &[u8], new_len: usize) -> Result<(usize, Vec<Part<'_>>), Error> {
    let (segment, parts, rest) = segment_entries(base_len, data, new_len);
    rest.map(|()| (segment, parts))
}

/// [`segment_parts`] up to the first entry that does not read, and why it does not (or that
/// bytes follow the last one): decoders decode the entries before it first, so that every entry
/// point names the first fault in the delta's order, as one streaming it meets them.
pub(crate) fn segment_entries(base_len: usize, data: &[u8], new_len: usize) -> (usize, Vec<Part<'_>>, Result<(), Error>) {
    let (mut segment, mut parts) = (0, Vec::new());
    let rest = read_segments(base_len, data, new_len, (&mut segment, &mut parts));
    (segment, parts, rest)
}

/// The segment size and the entries of [`segment_entries`], as read.
fn read_segments<'a>(base_len: usize, data: &'a [u8], new_len: usize, (segment, parts): (&mut usize, &mut Vec<Part<'a>>)) -> Result<(), Error> {
    let mut pos = 0;
    let next = |pos: &mut usize| -> Result<u64, Error> {
        let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
        *pos += used;
        Ok(value)
    };
    let log = next(&mut pos)?;
    if !segment_log_valid(log, new_len) {
        return Err(Error::Corrupt);
    }
    // A segment larger than the address space (32-bit targets) is longer than any data here:
    // as many segments as on 64-bit, one.
    *segment = usize::try_from(1u64 << log).unwrap_or(usize::MAX);
    let count = new_len.div_ceil(*segment);
    let max_body = max_body(log);
    #[allow(clippy::disallowed_methods)] // one a 2^16 bytes declared and a delta byte at most: 65,536 on 32-bit targets
    parts.reserve(count.min(data.len()));
    let mut covered = 0;
    while covered < count {
        let cursor = usize::try_from(next(&mut pos)?)
            .ok()
            .filter(|&c| c <= base_len)
            .ok_or(Error::Corrupt)?;
        let word = next(&mut pos)?;
        let (units, layout) = if word & 3 == LAYOUT_SEGMENTED {
            let units = usize::try_from(next(&mut pos)?)
                .ok()
                .filter(|&u| u <= count - covered)
                .ok_or(Error::Corrupt)?;
            let layout = next(&mut pos)?;
            if !group_valid(units, layout) {
                return Err(Error::Corrupt);
            }
            trace!("segment group", layout);
            (units, layout)
        } else {
            trace!("segment", word & 3);
            (1, word & 3)
        };
        if word >> 2 > max_body.saturating_mul(units as u64) {
            return Err(Error::Corrupt);
        }
        let len = usize::try_from(word >> 2).map_err(|_| Error::Corrupt)?;
        let body = data
            .get(pos..pos.saturating_add(len))
            .ok_or(Error::Truncated)?;
        pos += len;
        #[allow(clippy::disallowed_methods)] // within the room reserved above (pushes stop at `count`)
        parts.push((cursor, layout, body, units));
        covered += units;
    }
    // The delta ends with its last segment.
    if pos != data.len() {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Whether `log` is a segmented delta's for `new_len` bytes (FORMAT.md, "Segmented layout"): 16 to
/// 40, some new data, and more than half a segment of it unless `log` is 16 (one segment takes the
/// least `log` that holds it).
pub(crate) fn segment_log_valid(log: u64, new_len: usize) -> bool {
    (16..=40).contains(&log) && u64::try_from(new_len).unwrap_or(u64::MAX) > if log == 16 { 0 } else { 1 << (log - 1) }
}

/// The most bytes an entry of a segmented delta (`1 << log`-byte segments) may take per segment it
/// covers (FORMAT.md, "Segmented layout"): a stream decoder holds an entry's body before it
/// decodes it, so this bounds what it holds; every path refuses a longer body.
pub(crate) const fn max_body(log: u64) -> u64 {
    (1 << log) * 2 + (1 << 20)
}
