//! Streaming encode and decode, for new data too large to hold in memory.
//!
//! A base up to `BASE_WINDOW` bytes is indexed once, in full, before any new data is read,
//! so every window of the new data can copy from anywhere in it. A larger base is indexed a
//! window of it at a time, around where a sparse locator finds the new data's windows in it,
//! so the encoder reads only that part of the base (and the page cache holds it). The new
//! data is read window by window; each window becomes an independent segment, so memory stays
//! at the index plus a few windows. For a base too large for memory, pass a memory map of it.

use crate::prelude::*;

use std::io::{self, Read, Write};

use crate::{
    Error, Options, decode_segment, encode, layout_code, parallel, segmented_header,
    write_varint,
};

/// Each streamed segment covers `1 << STREAM_SEGMENT_LOG` bytes of new data: as in memory,
/// enough windows to keep every thread busy, and each picks its own layout (in tests 1 MiB).
const STREAM_SEGMENT_LOG: u32 = if cfg!(test) { 20 } else { 23 };

fn invalid(e: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// A segment to decode: base cursor, layout, body and the length it rebuilds.
type Segment = (usize, u64, Vec<u8>, usize);

/// Bases up to this size are indexed whole; larger ones a window this large at a time, and at
/// least `ROUNDS_PER_WINDOW` rounds of new data (in tests 8 MiB, so small inputs take that path).
const BASE_WINDOW: usize = if cfg!(test) { 1 << 23 } else { 1 << 31 };
const ROUNDS_PER_WINDOW: usize = 4;

/// Where the windows of new data lie in a base too large to index whole: 32-byte blocks of
/// the base at every `step`th position, by hash, up to `LOCATE_WAYS` positions per hash (the
/// same code recurs across versions of a program). Blocks of few distinct bytes (padding,
/// tables) are left out: one zero block placed windows of executables gigabytes away.
struct Locator<'a> {
    base: &'a [u8],
    step: usize,
    /// Block hash and base position plus one (0: empty), open addressing.
    slots: Vec<(u64, u64)>,
}

/// Bytes a [`Locator`] block hashes.
const LOCATE_LEN: usize = 32;

/// A locator samples at most this many blocks (16 bytes each in a table twice as large).
const LOCATE_SAMPLES: usize = 1 << 23;

/// Positions a locator keeps per block hash.
const LOCATE_WAYS: usize = 4;

/// Places in a window the locator looks from, and bytes it compares to accept a place.
const LOCATE_PROBES: usize = 8;
const LOCATE_CHECK: usize = 256;

/// Fewer distinct byte values than this make a block too common to place anything.
const LOCATE_DISTINCT: u32 = 8;

fn block_hash(data: &[u8]) -> u64 {
    data.as_chunks::<8>().0.iter().fold(0x9e37_79b9_7f4a_7c15u64, |h, w| {
        (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x2545_f491_4f6c_dd1d).rotate_left(29)
    })
}

fn distinct(data: &[u8]) -> u32 {
    let mut seen = [0u64; 4];
    for &b in data {
        seen[usize::from(b >> 6)] |= 1 << (b & 63);
    }
    seen.iter().map(|w| w.count_ones()).sum()
}

/// The slot of hash `h` in a table of `size` (a power of two) slots.
#[allow(clippy::cast_possible_truncation)] // the low bits are the slot
const fn slot_of(h: u64, size: usize) -> usize {
    (h as usize) & (size - 1)
}

/// The base position that new position `pos` lies at on `diagonal`, within the base.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)]
fn on_base(pos: usize, diagonal: i128, len: usize) -> usize {
    // Clamped to 0..=len first, so the cast keeps the value.
    (pos as i128 + diagonal).clamp(0, len as i128) as usize
}

impl<'a> Locator<'a> {
    fn new(base: &'a [u8], threads: usize) -> Self {
        let step = (base.len() / LOCATE_SAMPLES).max(LOCATE_LEN);
        let count = base.len().saturating_sub(LOCATE_LEN) / step + 1;
        let size = (2 * count).next_power_of_two();
        let chunk = count.div_ceil(threads.max(1)).max(1);
        let hashed = parallel(count.div_ceil(chunk), threads, |t| {
            (t * chunk..((t + 1) * chunk).min(count))
                .filter_map(|k| {
                    let block = base.get(k * step..k * step + LOCATE_LEN)?;
                    (distinct(block) >= LOCATE_DISTINCT).then(|| (block_hash(block), k * step))
                })
                .collect::<Vec<_>>()
        });
        let mut slots = vec![(0u64, 0u64); size];
        for (h, pos) in hashed.into_iter().flatten() {
            let (mut at, mut same) = (slot_of(h, size), 0);
            while slots[at].1 != 0 && same < LOCATE_WAYS {
                same += usize::from(slots[at].0 == h);
                at = (at + 1) & (size - 1);
            }
            if slots[at].1 == 0 {
                slots[at] = (h, pos as u64 + 1);
            }
        }
        Self { base, step, slots }
    }

    /// Where `window` starts in the base: as its first probe finds it (from the first place
    /// whose sampled block matches `LOCATE_CHECK` bytes), and as most of its probes do, the
    /// one nearest `expected` among equals (a window may span an insertion).
    fn find(&self, window: &[u8], expected: usize) -> (Option<usize>, Option<usize>) {
        let size = self.slots.len();
        let mut starts: Vec<usize> = Vec::with_capacity(LOCATE_PROBES);
        let mut first = None;
        for probe in 0..LOCATE_PROBES {
            let from = window.len() / LOCATE_PROBES * probe;
            let end = (from + self.step + LOCATE_LEN).min(window.len().saturating_sub(LOCATE_CHECK));
            let mut best: Option<usize> = None;
            for j in from..end {
                let block = &window[j..j + LOCATE_LEN];
                let h = block_hash(block);
                let mut at = slot_of(h, size);
                while self.slots[at].1 != 0 {
                    if self.slots[at].0 == h
                        && let Ok(p) = usize::try_from(self.slots[at].1 - 1)
                        && p >= j
                        && self.base.get(p..p + LOCATE_CHECK) == window.get(j..j + LOCATE_CHECK)
                        && best.is_none_or(|b| (p - j).abs_diff(expected) < b.abs_diff(expected))
                    {
                        best = Some(p - j);
                    }
                    at = (at + 1) & (size - 1);
                }
                if best.is_some() {
                    break;
                }
            }
            if probe == 0 {
                first = best;
            }
            starts.extend(best);
        }
        starts.sort_unstable();
        let mut pick: Option<(usize, usize)> = None;
        for run in starts.chunk_by(|a, b| a == b) {
            let better = pick.is_none_or(|(n, start)| {
                run.len() > n || (run.len() == n && run[0].abs_diff(expected) < start.abs_diff(expected))
            });
            if better {
                pick = Some((run.len(), run[0]));
            }
        }
        (first, pick.map(|(_, start)| start))
    }
}

/// Bytes [`read_window`] reserves at most before reading.
const WINDOW_RESERVE: usize = 1 << 24;

/// Reads up to `limit` bytes, fewer only at the end of the stream.
fn read_window(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    // A damaged length may claim gigabytes: memory grows only with what arrives.
    let mut buf = Vec::with_capacity(limit.min(WINDOW_RESERVE));
    reader.by_ref().take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Encodes the `new_len` bytes read from `new` as a delta against `base`, writing it to
/// `out`, with bounded memory. Returns the delta's size. Inputs small enough to be worth
/// comparing as a whole are encoded in memory, exactly as [`crate::encode_with`] would.
///
/// # Errors
///
/// Returns reading or writing errors, and `UnexpectedEof` if `new` holds fewer than
/// `new_len` bytes.
pub fn encode_stream(
    base: &[u8],
    mut new: impl Read,
    new_len: u64,
    mut out: impl Write,
    options: Options,
) -> io::Result<u64> {
    let segment = 1usize << STREAM_SEGMENT_LOG;
    let total =
        usize::try_from(new_len).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    if total < 2 * segment {
        let data = read_window(&mut new, total)?;
        if data.len() != total {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let delta = crate::encode_with(base, &data, options);
        out.write_all(&delta)?;
        return Ok(delta.len() as u64);
    }
    let threads = options.thread_count();
    let cfg = options.tuned().config();
    let span = BASE_WINDOW.max(ROUNDS_PER_WINDOW * threads.max(1) * segment);
    let whole = base.len() <= span;
    let locator = (!whole).then(|| Locator::new(base, threads));
    // The base window indexed now, and where in the base the new data runs (base position
    // minus new position), from the last windows the locator placed.
    let mut indexed: Option<((usize, usize), encode::Shared<'_>)> =
        whole.then(|| ((0, base.len()), encode::Shared::build(base, None, None, total, cfg, threads)));
    let mut diagonal: i128 = 0;
    let mut head = vec![crate::VERSION_BYTE];
    segmented_header(&mut head, base.len() as u64, new_len);
    write_varint(&mut head, u64::from(STREAM_SEGMENT_LOG));
    out.write_all(&head)?;
    let mut written = head.len() as u64;
    let mut start = 0;
    while start < total {
        let mut windows = Vec::with_capacity(threads);
        let mut offsets = Vec::with_capacity(threads);
        while windows.len() < threads && start < total {
            let window = read_window(&mut new, segment.min(total - start))?;
            if window.len() != segment.min(total - start) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offsets.push(start);
            start += window.len();
            windows.push(window);
        }
        let placed: Vec<(Option<usize>, Option<usize>)> = match &locator {
            Some(locator) => windows
                .iter()
                .zip(&offsets)
                .map(|(w, &o)| locator.find(w, on_base(o, diagonal, base.len())))
                .collect(),
            None => vec![(None, None); windows.len()],
        };
        if let Some(locator) = &locator {
            let mut found: Vec<i128> = placed
                .iter()
                .zip(&offsets)
                .filter_map(|(p, &o)| p.1.map(|p| i128::try_from(p).unwrap_or(0) - i128::try_from(o).unwrap_or(0)))
                .collect();
            if !found.is_empty() {
                found.sort_unstable();
                diagonal = found[found.len() / 2];
            }
            let (from, to) = (on_base(offsets[0], diagonal, base.len()), on_base(start, diagonal, base.len()));
            let quarter = span / 4;
            let fits = indexed.as_ref().is_some_and(|((lo, hi), _)| {
                *lo <= from.saturating_sub(quarter) && to.saturating_add(quarter).min(base.len()) <= *hi
            });
            if !fits {
                let middle = from / 2 + to / 2;
                let lo = middle.saturating_sub(span / 2).min(base.len().saturating_sub(span));
                let window = (lo, (lo + span).min(base.len()));
                // The old index goes before the new one is built: two would not fit the budget.
                drop(indexed.take());
                indexed = Some((window, encode::Shared::build_window(locator.base, window, total, cfg, threads)));
            }
        }
        let Some((_, shared)) = &indexed else {
            return Err(io::ErrorKind::Other.into());
        };
        let parts = parallel(windows.len(), threads, |k| {
            let cursor = match (&locator, placed[k]) {
                (None, _) => shared.cursor_for(&windows[k], offsets[k]),
                (Some(_), (Some(p), _) | (None, Some(p))) => p,
                (Some(_), (None, None)) => on_base(offsets[k], diagonal, base.len()),
            };
            (
                cursor,
                shared.encode_segment(&windows[k], offsets[k], cursor),
            )
        });
        for (cursor, (body, layout)) in parts {
            let mut frame = Vec::with_capacity(20);
            write_varint(&mut frame, cursor as u64);
            write_varint(&mut frame, ((body.len() as u64) << 2) | layout_code(layout));
            out.write_all(&frame)?;
            out.write_all(&body)?;
            written += (frame.len() + body.len()) as u64;
        }
    }
    Ok(written)
}

fn read_varint_io(reader: &mut impl Read) -> io::Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let mut byte = [0u8];
        reader.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 0x7f).checked_shl(shift).unwrap_or(0);
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(invalid(Error::Corrupt))
}

/// [`decode_stream`] with a base it may change while it decodes: a filtered delta is decoded
/// against the base filtered in place rather than a filtered copy of it (for a 300 MB base,
/// copying took about a tenth of the decode). The base is as it was when this returns.
///
/// # Errors
///
/// As [`decode_stream`].
pub fn decode_stream_mut(base: &mut [u8], mut delta: impl Read, mut out: impl Write) -> io::Result<u64> {
    let mut version = [0u8];
    delta.read_exact(&mut version)?;
    if version[0] != crate::filter::FILTER_BYTE {
        return decode_stream(base, io::Cursor::new(version).chain(delta), out);
    }
    let mut whole = version.to_vec();
    delta.read_to_end(&mut whole)?;
    let (choice, inner) = crate::filter::split(&whole[1..]).map_err(invalid)?;
    let data = if crate::filter::in_place(choice) && inner.first() == Some(&crate::VERSION_BYTE) {
        crate::filter::apply(choice, base, true);
        let decoded = crate::decode(base, inner);
        crate::filter::apply(choice, base, false);
        let mut data = decoded.map_err(invalid)?;
        crate::filter::apply(choice, &mut data, false);
        data
    } else {
        crate::decode(base, &whole).map_err(invalid)?
    };
    out.write_all(&data)?;
    Ok(data.len() as u64)
}

/// Decodes a delta read from `delta` against `base`, writing the rebuilt data to `out` with
/// bounded memory for segmented (large) deltas. Returns the number of bytes written.
///
/// # Errors
///
/// Returns reading or writing errors, and `InvalidData` if the delta is malformed or does
/// not belong to `base`.
pub fn decode_stream(base: &[u8], mut delta: impl Read, mut out: impl Write) -> io::Result<u64> {
    let mut version = [0u8];
    delta.read_exact(&mut version)?;
    if version[0] == crate::raw::RAW_BYTE {
        // Level 0 without copies from the new data: written straight from base and delta, without
        // building the new data in memory (on small edits of MB-sized files, allocating and
        // zeroing that memory was most of the time).
        let mut whole = version.to_vec();
        delta.read_to_end(&mut whole)?;
        if let Some(pieces) = crate::raw::pieces(base, &whole, usize::MAX).map_err(invalid)? {
            let mut written = 0;
            for piece in pieces {
                out.write_all(piece)?;
                written += piece.len() as u64;
            }
            return Ok(written);
        }
        let data = crate::decode(base, &whole).map_err(invalid)?;
        out.write_all(&data)?;
        return Ok(data.len() as u64);
    }
    if version[0] != crate::VERSION_BYTE {
        // The container and filter layers are decoded whole.
        let mut whole = version.to_vec();
        delta.read_to_end(&mut whole)?;
        let data = crate::decode(base, &whole).map_err(invalid)?;
        out.write_all(&data)?;
        return Ok(data.len() as u64);
    }
    let head = read_varint_io(&mut delta)?;
    let mut head_bytes = vec![crate::VERSION_BYTE];
    write_varint(&mut head_bytes, head);
    let new_len = crate::decoded_len(base.len(), &head_bytes).map_err(invalid)?;
    let segmented = head & 1 == 0 && (head >> 1) & 3 == crate::LAYOUT_SEGMENTED;
    if !segmented {
        let mut rest = head_bytes;
        delta.read_to_end(&mut rest)?;
        let data = crate::decode(base, &rest).map_err(invalid)?;
        out.write_all(&data)?;
        return Ok(data.len() as u64);
    }
    let log = read_varint_io(&mut delta)?;
    if !(16..=40).contains(&log) {
        return Err(invalid(Error::Corrupt));
    }
    let segment = 1usize << log;
    let max_body = (segment as u64) * 2 + (1 << 20);
    // The next segment's header and body, with the length it rebuilds, or `None` at the end.
    let mut at = 0;
    let next = || -> io::Result<Option<Segment>> {
        if at >= new_len {
            return Ok(None);
        }
        // As the in-memory decoder: a segment cannot start past the end of the base.
        let cursor = usize::try_from(read_varint_io(&mut delta)?)
            .ok()
            .filter(|&c| c <= base.len())
            .ok_or_else(|| invalid(Error::Corrupt))?;
        let word = read_varint_io(&mut delta)?;
        let (units, layout) = if word & 3 == crate::LAYOUT_SEGMENTED {
            let units = usize::try_from(read_varint_io(&mut delta)?)
                .ok()
                .filter(|&u| u >= 2 && u <= (new_len - at).div_ceil(segment))
                .ok_or_else(|| invalid(Error::Corrupt))?;
            let layout = read_varint_io(&mut delta)?;
            if layout > crate::LAYOUT_FAST || layout == crate::LAYOUT_SEGMENTED {
                return Err(invalid(Error::Corrupt));
            }
            (units, layout)
        } else {
            (1, word & 3)
        };
        if word >> 2 > max_body * units as u64 {
            return Err(invalid(Error::Corrupt));
        }
        let body = read_window(
            &mut delta,
            usize::try_from(word >> 2).map_err(|_| invalid(Error::Corrupt))?,
        )?;
        if body.len() as u64 != word >> 2 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let len = (units * segment).min(new_len - at);
        at += len;
        Ok(Some((cursor, layout, body, len)))
    };
    decode_in_order(base, next, &mut out, new_len.div_ceil(segment))?;
    Ok(new_len as u64)
}

/// Decodes the segments `next` reads, in parallel, writing them to `out` in order.
fn decode_in_order(
    base: &[u8],
    mut next: impl FnMut() -> io::Result<Option<Segment>>,
    out: &mut impl Write,
    segments: usize,
) -> io::Result<()> {
    let threads = crate::decode_threads(segments);
    if threads == 1 {
        let mut buffer = Vec::new();
        while let Some((cursor, layout, body, len)) = next()? {
            buffer = decode_segment(base, &body, layout, len, cursor, buffer).map_err(invalid)?;
            out.write_all(&buffer)?;
        }
        return Ok(());
    }
    // Workers decode segments while this thread reads the delta and writes the decoded
    // segments in order: writing a 127 MB binary after each batch of segments, with the
    // workers idle, took as long as decoding it (L1 to a file 0.17 s, to /dev/null 0.09).
    let ahead = 2 * threads;
    let buffers = crate::Buffers::default();
    let (jobs, queue) = std::sync::mpsc::channel::<(usize, Segment)>();
    let queue = std::sync::Mutex::new(queue);
    std::thread::scope(|scope| -> io::Result<()> {
        // Dropped on any return, which ends the workers.
        let jobs = jobs;
        let buffers = &buffers;
        let (results, decoded) = std::sync::mpsc::channel();
        // Workers start with the jobs, one per job up to `threads`: a delta of a few segments
        // spawned all of them (a 2.5 MB font in 3 segments: 16 threads, a third of its time).
        let mut workers = 0;
        let mut ready = std::collections::BTreeMap::new();
        let (mut sent, mut written, mut more) = (0, 0, true);
        loop {
            while more && sent - written < ahead {
                match next()? {
                    Some(job) => {
                        if workers < threads {
                            workers += 1;
                            let (queue, results) = (&queue, results.clone());
                            scope.spawn(move || {
                                loop {
                                    let job = queue
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .recv();
                                    let Ok((k, (cursor, layout, body, len))) = job else {
                                        break;
                                    };
                                    let part = decode_segment(
                                        base,
                                        &body,
                                        layout,
                                        len,
                                        cursor,
                                        buffers.take(),
                                    );
                                    if results.send((k, part)).is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                        // Workers only stop once the queue is dropped.
                        let _ = jobs.send((sent, job));
                        sent += 1;
                    }
                    None => more = false,
                }
            }
            if written == sent {
                break;
            }
            while !ready.contains_key(&written) {
                let (k, part) = decoded.recv().map_err(|_| invalid(Error::Corrupt))?;
                ready.insert(k, part);
            }
            let part = ready.remove(&written).unwrap_or(Err(Error::Corrupt));
            let part = part.map_err(invalid)?;
            out.write_all(&part)?;
            buffers.give(part);
            written += 1;
        }
        Ok(())
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn noise(len: usize, mut x: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect()
    }

    /// A base larger than the window: the new data, the base with 100 KB inserted in the middle
    /// and scattered edits, is placed by the locator and copied from moving windows.
    #[test]
    #[allow(clippy::manual_assert_eq)] // assert_eq! would print 24 MB on failure
    fn windowed_base_round_trips_and_finds_moved_data() {
        let base = noise(24 << 20, 0x1234_5678);
        let mut new = base[..10 << 20].to_vec();
        new.extend_from_slice(&noise(100_000, 99));
        new.extend_from_slice(&base[10 << 20..]);
        for k in 0..50 {
            let at = k * 517_001 % new.len();
            new[at] ^= 0x5a;
        }
        let mut delta = Vec::new();
        encode_stream(&base, &new[..], new.len() as u64, &mut delta, Options::default().threads(2)).unwrap();
        assert!(delta.len() < 200_000, "{}", delta.len());
        let mut back = Vec::new();
        decode_stream(&base, &delta[..], &mut back).unwrap();
        assert!(back == new);
    }
}
