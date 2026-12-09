//! Level 0: the fastest level's parse with its operations and literals written raw, for
//! decoding at the speed of copying.
//!
//! Entropy coding the literals one byte at a time is most of what decoding the other levels
//! costs: a serial chain of table lookups, about 10 ns per byte. Here a literal run is the bytes
//! themselves and an operation a varint or two, so the decoder only copies, as gdelta's does,
//! while the parse (cursor-relative copies from the base, copies from the new data) keeps the
//! delta about half the size of gdelta's.
//!
//! After the first byte ([`RAW_BYTE`]) and a varint with the zigzagged size difference
//! `new_len - base_len` (as a coded delta's header has it) come operations until the new data
//! is complete. Each starts with a varint `(len - 1) << 2 | kind`:
//! - kind 0: `len` literal bytes follow;
//! - kind 1: copy `len` bytes from the base at the cursor;
//! - kind 2: a zigzagged varint `d` follows; copy from the base at `cursor + d`;
//! - kind 3: a varint `dist` (at least 1) follows; copy from `dist` bytes back in the new data
//!   (overlapping copies repeat bytes).
//!
//! The cursor starts at 0 and moves to the end of every base copy. Where the operations end
//! before the new data is complete, the last one must be a copy of 1 byte (`len - 1` of 0), and
//! that copy goes on to the end: almost every delta ends with a copy of the common suffix,
//! whose length took two or three bytes. (One-byte base copies are written as literals
//! elsewhere, so that a delta cut after one is refused.)

use crate::prelude::*;

use crate::codec::{Src, State};
use crate::encode::Ops;
use crate::{Error, read_varint, write_varint};

/// First byte of a level-0 delta.
pub(crate) const RAW_BYTE: u8 = 0x50;

/// First byte of a level-0 delta in segments: after the size difference, a varint count and
/// for each segment varints with the length of the data it rebuilds and of its operations; then
/// the segments' operations, each as after a [`RAW_BYTE`] header but referring only to the data
/// it rebuilds itself, with the base cursor starting at 0 (they write every operation whole).
pub(crate) const SEGMENTED_BYTE: u8 = 0x60;

const LITERALS: u64 = 0;
const AT_CURSOR: u64 = 1;
const BASE: u64 = 2;
const TARGET: u64 = 3;

/// Writes the delta for `parts`, the parses of consecutive windows of `new`, each with the base
/// cursor it starts from. Their base copies need not be exact: differing bytes become literals.
/// More than one window is written segmented ([`SEGMENTED_BYTE`]), to be decoded in parallel.
/// The first `prefix` and last `suffix` bytes of `new` are known to equal the base's.
#[allow(clippy::disallowed_methods)] // encoder: the segments' bodies held, copied (32-bit targets: into room made for them at once)
pub(crate) fn encode(
    base: &[u8],
    new: &[u8],
    parts: &[(usize, Ops)],
    edges: (usize, usize),
) -> Vec<u8> {
    let mut i = 0;
    let bodies: Vec<(usize, Vec<u8>)> = parts
        .iter()
        .map(|(cursor, ops)| {
            let start = i;
            let mut w = Writer {
                out: Vec::new(),
                cursor: 0,
                literals: 0..0,
                single: parts.len() == 1,
            };
            i = write_ops(&mut w, base, new, start, ops, *cursor, edges, true);
            w.flush(new);
            (i - start, w.out)
        })
        .collect();
    let mut out = vec![if bodies.len() == 1 { RAW_BYTE } else { SEGMENTED_BYTE }];
    write_varint(&mut out, crate::size_diff(base, new));
    if bodies.len() > 1 {
        write_varint(&mut out, bodies.len() as u64);
        for (len, body) in &bodies {
            write_varint(&mut out, *len as u64);
            write_varint(&mut out, body.len() as u64);
        }
    }
    // 32-bit targets: room for the bodies at once, or none to be had, as memory (doubled past
    // 1 GiB, room for incompressible data asked for more than a `Vec` holds and panicked; council
    // round 16, Neon M2).
    if !crate::stream_held(new.len()) {
        crate::exact_room(&mut out, bodies.iter().map(|b| b.1.len()).sum());
    }
    for (_, body) in &bodies {
        out.extend_from_slice(body);
    }
    out
}

/// Research (exec round 64): `parts` as [`encode`] takes them, written as one stream
/// ([`RAW_BYTE`]): the windows' operations one after the other, base copies against one cursor.
#[allow(clippy::disallowed_methods)] // encoder: the operations' bytes, fewer than the new data held
pub(crate) fn encode_one(base: &[u8], new: &[u8], parts: &[(usize, Ops)], edges: (usize, usize)) -> Vec<u8> {
    let mut w = Writer { out: Vec::new(), cursor: 0, literals: 0..0, single: true };
    let mut i = 0;
    for (k, (cursor, ops)) in parts.iter().enumerate() {
        i = write_ops(&mut w, base, new, i, ops, *cursor, edges, k + 1 == parts.len());
    }
    w.flush(new);
    let mut out = vec![RAW_BYTE];
    write_varint(&mut out, crate::size_diff(base, new));
    out.extend_from_slice(&w.out);
    out
}

/// Writes `ops`, the parse from the base cursor `cursor` of `new` from `i` on, and returns
/// where they end; `last_part`: they end the stream.
#[allow(clippy::too_many_arguments)]
fn write_ops(
    w: &mut Writer,
    base: &[u8],
    new: &[u8],
    mut i: usize,
    ops: &Ops,
    cursor: usize,
    (prefix, suffix): (usize, usize),
    last_part: bool,
) -> usize {
    let mut st = State::at(cursor);
    let end = i + ops.iter().map(|op| op.1).sum::<usize>();
    for &(src, len) in ops {
        match src {
            None => {
                w.literal(new, i, len);
                st.push_literals(len);
            }
            Some(src) => {
                if let Some(from) = st.base_offset(src) {
                    // Bytes of the common prefix and suffix copied from their own place are
                    // exact; elsewhere exact stretches become copies, the bytes between them
                    // literals.
                    let exact = |k: usize| {
                        let at = i + k;
                        if from == i && at < prefix {
                            (prefix - at).min(len - k)
                        } else if from + new.len() == i + base.len() && at >= new.len() - suffix {
                            len - k
                        } else {
                            0
                        }
                    };
                    let mut k = 0;
                    while k < len {
                        let mut same = exact(k);
                        if same == 0 {
                            // Up to where the suffix starts, then all of it if reached.
                            let stop = if from + new.len() == i + base.len() {
                                (new.len() - suffix).clamp(i + k, i + len)
                            } else {
                                i + len
                            };
                            same = crate::encode::match_len(&base[from + k..], &new[i + k..stop]);
                            if i + k + same == stop {
                                same += exact(stop - i);
                            }
                        }
                        let last = last_part && i + k + same == end;
                        if same >= MIN_RAW_COPY || (same > 0 && k + same == len && (same > 1 || last || !w.single)) {
                            w.base_copy(new, from + k, same, last);
                            k += same;
                        } else {
                            let run = same.max(1);
                            w.literal(new, i + k, run);
                            k += run;
                        }
                    }
                } else if let Src::Target(dist) = src {
                    w.target_copy(new, dist, len, last_part && i + len == end);
                }
                st.apply(src, len);
            }
        }
        i += len;
    }
    i
}

/// Shorter exact stretches of an inexact base copy are written as literals.
const MIN_RAW_COPY: usize = 4;

/// Bytes of `value` as a varint.
pub(crate) fn varint_len(value: u64) -> usize {
    (64 - (value | 1).leading_zeros() as usize).div_ceil(7)
}

/// Bytes of the varint an operation of `len` bytes starts with.
pub(crate) fn op_len(len: usize) -> usize {
    varint_len((len as u64 - 1) << 2)
}

/// Bytes of a base copy's offset from `from` with the cursor at `cursor` (none at the cursor).
pub(crate) fn offset_len(from: usize, cursor: usize) -> usize {
    if from == cursor {
        return 0;
    }
    let d = from.wrapping_sub(cursor).cast_signed() as i64;
    varint_len(((d << 1) ^ (d >> 63)).cast_unsigned())
}

struct Writer {
    out: Vec<u8>,
    cursor: usize,
    /// Literals not written yet, as a range of the new data (adjacent runs merge).
    literals: core::ops::Range<usize>,
    /// The delta is one stream ([`RAW_BYTE`]).
    single: bool,
}

impl Writer {
    fn literal(&mut self, new: &[u8], at: usize, len: usize) {
        if self.literals.is_empty() {
            self.literals = at..at;
        }
        if self.literals.end == at {
            self.literals.end += len;
        } else {
            self.flush(new);
            self.literals = at..at + len;
        }
    }

    fn flush(&mut self, new: &[u8]) {
        if !self.literals.is_empty() {
            let run = self.literals.clone();
            self.op(LITERALS, run.len());
            #[allow(clippy::disallowed_methods)] // encoder: the literals of the new data held
            self.out.extend_from_slice(&new[run]);
            self.literals = 0..0;
        }
    }

    fn op(&mut self, kind: u64, len: usize) {
        write_varint(&mut self.out, ((len as u64 - 1) << 2) | kind);
    }

    /// A copy's operation; `last`: it ends a delta in one stream, so 1 byte is written and the
    /// decoder goes on to the end.
    fn copy_op(&mut self, kind: u64, len: usize, last: bool) {
        self.op(kind, if last && self.single { 1 } else { len });
    }

    fn base_copy(&mut self, new: &[u8], from: usize, len: usize, last: bool) {
        self.flush(new);
        if from == self.cursor {
            self.copy_op(AT_CURSOR, len, last);
        } else {
            self.copy_op(BASE, len, last);
            // Offsets fit in 63 bits: inputs are slices.
            let d = from.wrapping_sub(self.cursor).cast_signed() as i64;
            write_varint(&mut self.out, ((d << 1) ^ (d >> 63)).cast_unsigned());
        }
        self.cursor = from + len;
    }

    fn target_copy(&mut self, new: &[u8], dist: usize, len: usize, last: bool) {
        self.flush(new);
        self.copy_op(TARGET, len, last);
        write_varint(&mut self.out, dist as u64);
    }
}

fn read(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
    Ok(value)
}

/// The length of the data a level-0 delta rebuilds from a base of `base_len` bytes.
pub(crate) fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    crate::len_after(base_len, size_diff(delta)?)
}

/// The size difference a level-0 delta's header gives ([`crate::size_diff`]).
pub(crate) fn size_diff(delta: &[u8]) -> Result<u64, Error> {
    read(delta, &mut 1)
}

/// Where the operations `ops` end before the output does (reading the next one stopped at `pos`),
/// the last one, whose tag is at `last`, must be a copy of 1 byte, and it goes on to the end: the
/// source it goes on from (base copies at the cursor, `cursor`).
#[cold]
fn going_on(ops: &[u8], pos: usize, last: usize, cursor: usize) -> Option<From> {
    if pos != ops.len() {
        return None;
    }
    let mut at = last;
    match varint(ops, &mut at).ok()? {
        AT_CURSOR | BASE => Some(From::Base(cursor)),
        TARGET => usize::try_from(varint(ops, &mut at).ok()?).ok().map(From::Back),
        _ => None,
    }
}

/// Rebuilds the new data from a level-0 delta.
pub(crate) fn decode(base: &[u8], delta: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
    let mut pos = 1;
    let new_len = crate::len_after(base.len(), read(delta, &mut pos)?)?;
    lim.output(new_len)?;
    let threads = crate::decode_cores().min(new_len / PARALLEL_SPLIT);
    // With a memory limit on one thread: the threads' split holds every operation first; and
    // where they cannot be held, a byte each at least, 16 bytes each as they double (32-bit
    // targets: a valid 128 MiB delta's panicked with "capacity overflow"; council round 15, Neon
    // M3).
    if threads > 1 && !lim.limited() && delta.len() - pos <= isize::MAX.unsigned_abs() / (2 * size_of::<(usize, usize, From)>()) {
        return decode_parallel(base, delta, pos, new_len, threads);
    }
    crate::codec::decode_plain(Vec::new(), new_len, |out| {
        // Saturating: shifted, a delta past 16 MiB wrapped on 32-bit targets (less memory backed
        // ahead, the decode slower; council round 13 sweep).
        out.buf.prepare(new_len.min(base.len().saturating_add(delta.len().saturating_mul(256))));
        decode_one(base, delta, pos, new_len, &mut out.buf)
    })
}

/// [`decode`] on one thread, the operations from `pos`, into `out`.
fn decode_one(base: &[u8], delta: &[u8], mut pos: usize, new_len: usize, out: &mut crate::codec::Buf<'_>) -> Result<(), Error> {
    // `refuse`: the kinds the next operation may not have ([`ANY`]).
    let (mut cursor, mut last, mut refuse) = (0usize, usize::MAX, 0u32);
    while out.len() < new_len {
        let at = pos;
        let tag = match varint_hot(delta, &mut pos) {
            Ok(tag) => tag,
            Err(error) => {
                let rest = new_len - out.len();
                trace!("level 0 continued", 1);
                match going_on(delta, pos, last, cursor).ok_or(error)? {
                    From::Base(from) => append(out, base.get(from..).and_then(|b| b.get(..rest)).ok_or(Error::Corrupt)?),
                    From::Back(dist) if dist > 0 && dist <= out.len() => crate::codec::copy_back(out, dist, rest),
                    _ => return Err(Error::Corrupt),
                }
                refuse = ANY;
                break;
            }
        };
        if refuse >> (tag & 3) & 1 != 0 {
            return Err(Error::Corrupt);
        }
        last = at;
        trace!("level 0 operation", tag & 3);
        let len = usize::try_from(tag >> 2)
            .ok()
            .and_then(|l| l.checked_add(1))
            .filter(|&l| l <= new_len - out.len())
            .ok_or(Error::Corrupt)?;
        match tag & 3 {
            LITERALS => {
                let end = pos.checked_add(len).ok_or(Error::Corrupt)?;
                crate::codec::append_from(out, delta.get(pos..end).ok_or(Error::Truncated)?, &delta[pos..]);
                pos = end;
                refuse = 1 << LITERALS;
            }
            AT_CURSOR | BASE => {
                if tag & 3 == BASE {
                    let z = varint_hot(delta, &mut pos)?;
                    if z == 0 {
                        return Err(Error::Corrupt);
                    }
                    let d = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    let d = isize::try_from(d).map_err(|_| Error::Corrupt)?;
                    cursor = cursor.checked_add_signed(d).ok_or(Error::Corrupt)?;
                }
                let end = cursor.checked_add(len).ok_or(Error::Corrupt)?;
                crate::codec::append_from(out, base.get(cursor..end).ok_or(Error::Corrupt)?, &base[cursor..]);
                cursor = end;
                refuse = refused_after_copy(len);
            }
            _ => {
                let dist = usize::try_from(varint_hot(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
                if dist == 0 || dist > out.len() {
                    return Err(Error::Corrupt);
                }
                crate::codec::copy_back_short(out, dist, len);
                refuse = refused_after_copy(len);
            }
        }
    }
    // The delta ends with its operations, the last, where a copy reaching `new_len`, of 1 byte.
    if pos < delta.len() || (refuse == 0 && last != usize::MAX) { Err(Error::Corrupt) } else { Ok(()) }
}

/// The kinds of operation that may not follow one (`refuse`, a bit per kind; FORMAT.md, "Level
/// 0"): after a literal operation another, after a copy of 1 byte any ([`ANY`]: it is the last
/// one). A copy of more bytes leaves 0, which the last operation may not: a copy reaching
/// `new_len` is written as one of 1 byte that goes on.
const ANY: u32 = 0b1111;

/// [`ANY`] after a copy of 1 byte, else 0.
#[inline(always)]
fn refused_after_copy(len: usize) -> u32 {
    if len == 1 { ANY } else { 0 }
}

/// Rebuilds the new data from a segmented level-0 delta, the segments on all threads.
pub(crate) fn decode_segmented(base: &[u8], delta: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
    let mut pos = 1;
    let new_len = crate::len_after(base.len(), read(delta, &mut pos)?)?;
    lim.output(new_len)?;
    // Each segment takes a byte at least: a count the bytes left cannot hold is cut short
    // (FORMAT.md, "Errors": a declared count against the bytes left, as soon as it is read).
    let count = usize::try_from(read(delta, &mut pos)?)
        .ok()
        .filter(|&c| c <= delta.len() - pos)
        .ok_or(Error::Truncated)?;
    // Two segments at least, none empty (FORMAT.md, "In segments"): one is a `RAW_BYTE` delta.
    if count < 2 {
        return Err(Error::Corrupt);
    }
    // The segments' table and places.
    let _held = lim.take(count.saturating_mul(size_of::<(usize, usize)>() + size_of::<(&mut [u8], &[u8])>()))?;
    // Room for the segments the bytes left can hold, 2 at least a segment, and too large where
    // that or their places are more than a `Vec` holds (32-bit targets: a 256 MiB delta's
    // table and places asked for 2 GiB and panicked; council round 14, Neon L4).
    let mut table = crate::held(count.min((delta.len() - pos) / 2))?;
    let (mut total, mut bodies, mut empty) = (0usize, 0usize, false);
    for _ in 0..count {
        let len = usize::try_from(read(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
        let body = usize::try_from(read(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
        total = total.checked_add(len).ok_or(Error::Corrupt)?;
        bodies = bodies.checked_add(body).ok_or(Error::Corrupt)?;
        empty |= len == 0;
        #[allow(clippy::disallowed_methods)] // within its room: one a 2 bytes of the delta (`held` above)
        table.push((len, body));
    }
    if empty || total != new_len || pos.checked_add(bodies) != Some(delta.len()) {
        return Err(Error::Corrupt);
    }
    let mut out = crate::zeroed(new_len)?;
    let mut parts = crate::held(count)?;
    let mut rest: &mut [u8] = &mut out;
    for &(len, body) in &table {
        let (part, tail) = core::mem::take(&mut rest).split_at_mut(len);
        #[allow(clippy::disallowed_methods)] // within its room: `count`
        parts.push((part, &delta[pos..pos + body]));
        pos += body;
        rest = tail;
    }
    // A thread per segment of at least the smallest the encoder writes: a delta of many tiny
    // segments starts no more threads than one of large segments would.
    let threads = crate::sync::threads_for(crate::decode_cores(), new_len.div_ceil(1 << crate::MIN_BINARY_SEGMENT_LOG), 1);
    let per = count.div_ceil(threads).max(1);
    let jobs: Vec<_> = parts
        .chunks_mut(per)
        .map(|group| move || group.iter_mut().try_for_each(|(part, body)| decode_into(base, body, part)))
        .collect();
    crate::sync::run_all(jobs).into_iter().collect::<Result<(), Error>>()?;
    Ok(out)
}

/// Rebuilds `out` from the operations `ops`, which must fill it exactly.
fn decode_into(base: &[u8], ops: &[u8], out: &mut [u8]) -> Result<(), Error> {
    // `refuse` as in [`decode_one`], literal operations only: segments may have copies of 1 byte
    // anywhere.
    let (mut pos, mut at, mut cursor, mut refuse) = (0usize, 0usize, 0usize, 0u32);
    while at < out.len() {
        let tag = varint_hot(ops, &mut pos)?;
        if refuse >> (tag & 3) & 1 != 0 {
            return Err(Error::Corrupt);
        }
        let len = usize::try_from(tag >> 2)
            .ok()
            .and_then(|l| l.checked_add(1))
            .filter(|&l| l <= out.len() - at)
            .ok_or(Error::Corrupt)?;
        match tag & 3 {
            LITERALS => {
                let end = pos.checked_add(len).ok_or(Error::Corrupt)?;
                out[at..at + len].copy_from_slice(ops.get(pos..end).ok_or(Error::Truncated)?);
                pos = end;
                refuse = 1 << LITERALS;
            }
            AT_CURSOR | BASE => {
                refuse = 0;
                if tag & 3 == BASE {
                    let z = varint_hot(ops, &mut pos)?;
                    if z == 0 {
                        return Err(Error::Corrupt);
                    }
                    let d = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    let d = isize::try_from(d).map_err(|_| Error::Corrupt)?;
                    cursor = cursor.checked_add_signed(d).ok_or(Error::Corrupt)?;
                }
                let end = cursor.checked_add(len).ok_or(Error::Corrupt)?;
                out[at..at + len].copy_from_slice(base.get(cursor..end).ok_or(Error::Corrupt)?);
                cursor = end;
            }
            _ => {
                refuse = 0;
                let dist = usize::try_from(varint_hot(ops, &mut pos)?).map_err(|_| Error::Corrupt)?;
                let from = at.checked_sub(dist).filter(|_| dist > 0).ok_or(Error::Corrupt)?;
                if dist >= len {
                    out.copy_within(from..from + len, at);
                } else {
                    for k in 0..len {
                        out[at + k] = out[from + k];
                    }
                }
            }
        }
        at += len;
    }
    if pos == ops.len() { Ok(()) } else { Err(Error::Corrupt) }
}

/// Outputs of at least two such pieces are decoded on several threads, as gdelta's are (a
/// 50 MB tarball rebuilt in 3.2 ms by gdelta, 4.6 ms here on one thread).
const PARALLEL_SPLIT: usize = 4 << 20;

/// Where an operation's bytes come from.
#[derive(Clone, Copy)]
pub(crate) enum From {
    Delta(usize),
    Base(usize),
    Back(usize),
}

/// [`decode`] on `threads` threads, from the operations at `pos`: they are read and checked
/// first; then literals and base copies are written by parts of the output in parallel, and
/// last the copies from the new data in order, whose sources are complete by then.
fn decode_parallel(
    base: &[u8],
    delta: &[u8],
    pos: usize,
    new_len: usize,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    // Room first, as the one-thread path takes it: a length it cannot have is too large there,
    // whatever the operations (pages zeroed lazily: none is touched before they are checked).
    let mut out = crate::zeroed(new_len)?;
    let ops = operations(base, delta, pos, new_len)?;
    let per = new_len.div_ceil(threads);
    #[allow(clippy::disallowed_methods)] // one a thread
    let mut jobs = Vec::with_capacity(threads);
    let mut rest: &mut [u8] = &mut out;
    let (mut done, mut first) = (0, 0);
    for t in 1..=threads {
        // Parts end where an operation starts.
        let last = ops.partition_point(|o| o.0 < (t * per).min(new_len));
        let stop = ops.get(last).map_or(new_len, |o| o.0);
        let (part, tail) = core::mem::take(&mut rest).split_at_mut(stop - done);
        let (mine, start) = (&ops[first..last], done);
        #[allow(clippy::disallowed_methods)] // within its room: one a thread
        jobs.push(move || {
            for &(at, len, from) in mine {
                let dst = &mut part[at - start..at - start + len];
                match from {
                    From::Delta(p) => dst.copy_from_slice(&delta[p..p + len]),
                    From::Base(p) => dst.copy_from_slice(&base[p..p + len]),
                    From::Back(_) => {}
                }
            }
        });
        (rest, done, first) = (tail, stop, last);
    }
    crate::sync::run_all(jobs);
    for &(at, len, from) in &ops {
        if let From::Back(dist) = from {
            let from = at - dist;
            if dist >= len {
                out.copy_within(from..from + len, at);
            } else {
                for k in 0..len {
                    out[at + k] = out[from + k];
                }
            }
        }
    }
    Ok(out)
}

/// The operations from `pos` that rebuild `new_len` bytes, with their output positions, every
/// source checked against `base`, `delta` and the output so far.
fn operations(
    base: &[u8],
    delta: &[u8],
    mut pos: usize,
    new_len: usize,
) -> Result<Vec<(usize, usize, From)>, Error> {
    let mut ops = Vec::new();
    // `refuse` as in [`decode_one`].
    let (mut at, mut cursor, mut refuse) = (0usize, 0usize, 0u32);
    while at < new_len {
        let tag = match varint_hot(delta, &mut pos) {
            Ok(tag) => tag,
            Err(error) => {
                // The operations ended early: the last one goes on, a copy of 1 byte.
                let rest = new_len - at;
                // Past the end of the base: corrupt, as decode_one has it (that copy of one byte
                // ended in the base: `p < base.len()`).
                let from = match ops.last() {
                    Some(&(_, 1, From::Base(p))) if pos == delta.len() && rest <= base.len() - (p + 1) => From::Base(p + 1),
                    Some(&(_, 1, From::Base(_))) if pos == delta.len() => return Err(Error::Corrupt),
                    Some(&(_, 1, From::Back(dist))) if pos == delta.len() => From::Back(dist),
                    _ => return Err(error),
                };
                #[allow(clippy::disallowed_methods)] // one an operation of a delta byte at least: `decode` checks the delta against what they take first, `pieces` against `MIN_PIECE`
                ops.push((at, rest, from));
                refuse = ANY;
                break;
            }
        };
        if refuse >> (tag & 3) & 1 != 0 {
            return Err(Error::Corrupt);
        }
        let len = usize::try_from(tag >> 2)
            .ok()
            .and_then(|l| l.checked_add(1))
            .filter(|&l| l <= new_len - at)
            .ok_or(Error::Corrupt)?;
        let from = match tag & 3 {
            LITERALS => {
                let end = pos.checked_add(len).filter(|&e| e <= delta.len()).ok_or(Error::Truncated)?;
                let from = From::Delta(pos);
                pos = end;
                refuse = 1 << LITERALS;
                from
            }
            AT_CURSOR | BASE => {
                if tag & 3 == BASE {
                    let z = varint_hot(delta, &mut pos)?;
                    if z == 0 {
                        return Err(Error::Corrupt);
                    }
                    let d = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    let d = isize::try_from(d).map_err(|_| Error::Corrupt)?;
                    cursor = cursor.checked_add_signed(d).ok_or(Error::Corrupt)?;
                }
                let end = cursor.checked_add(len).filter(|&e| e <= base.len()).ok_or(Error::Corrupt)?;
                let from = From::Base(cursor);
                cursor = end;
                refuse = refused_after_copy(len);
                from
            }
            _ => {
                let dist = usize::try_from(varint_hot(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
                if dist == 0 || dist > at {
                    return Err(Error::Corrupt);
                }
                refuse = refused_after_copy(len);
                From::Back(dist)
            }
        };
        #[allow(clippy::disallowed_methods)] // one an operation of a delta byte at least: `decode` checks the delta against what they take first, `pieces` against `MIN_PIECE`
        ops.push((at, len, from));
        at += len;
    }
    if pos < delta.len() || (refuse == 0 && !ops.is_empty()) {
        return Err(Error::Corrupt);
    }
    Ok(ops)
}

/// The pieces of base and delta that a level-0 delta's new data consists of, in order: such data
/// can be written out without being built in memory. Copies from the new data become the pieces
/// they copy (overlapping ones a chunk at a time). `None` when the pieces would average under
/// `MIN_PIECE` bytes (heavily changed data, runs of short repeats): such data is cheaper to build
/// in memory.
pub(crate) fn pieces<'a>(
    base: &'a [u8],
    delta: &'a [u8],
    lim: crate::Lim<'_>,
) -> Result<Option<Vec<&'a [u8]>>, Error> {
    let mut pos = 1;
    let new_len = crate::len_after(base.len(), read(delta, &mut pos)?)?;
    lim.output(new_len)?;
    let mut max_pieces = new_len / MIN_PIECE;
    // Every operation takes at least a byte, so this many operations cannot be few enough.
    let ops = delta.len() - pos;
    if ops > max_pieces {
        return Ok(None);
    }
    // With a limit, the tables first: the operations (32 bytes each, growing) and at most two
    // pieces for each (24 bytes each, growing); where they do not fit, the data is built.
    let _tables = if lim.limited() {
        max_pieces = max_pieces.min(2 * ops);
        let Ok(tables) = lim.take(ops.saturating_mul(PIECE_TABLES)) else { return Ok(None) };
        Some(tables)
    } else {
        None
    };
    let ops = operations(base, delta, pos, new_len)?;
    if ops.len() > max_pieces {
        return Ok(None);
    }
    // Each piece with where it starts in the new data.
    #[allow(clippy::disallowed_methods)] // one an operation, at most 2^26 (`pieces` refuses more)
    let mut pieces: Vec<(usize, &[u8])> = Vec::with_capacity(ops.len());
    let mut at = 0;
    for (_, len, from) in ops {
        match from {
            #[allow(clippy::disallowed_methods)] // within its room: one an operation
            From::Delta(p) => pieces.push((at, &delta[p..p + len])),
            #[allow(clippy::disallowed_methods)] // within its room: one an operation
            From::Base(p) => pieces.push((at, &base[p..p + len])),
            From::Back(dist) => {
                let (mut src, mut left) = (at - dist, len);
                let mut written = at;
                while left > 0 {
                    // Only what is already written can be copied.
                    let chunk = left.min(written - src);
                    let mut k = pieces.partition_point(|p| p.0 + p.1.len() <= src);
                    let mut need = chunk;
                    let mut from_at = src;
                    while need > 0 {
                        let (start, bytes) = pieces[k];
                        let skip = from_at - start;
                        let take = need.min(bytes.len() - skip);
                        #[allow(clippy::disallowed_methods)] // at most `max_pieces` (under 2^26: returns past it)
                        pieces.push((written + (chunk - need), &bytes[skip..skip + take]));
                        if pieces.len() > max_pieces {
                            return Ok(None);
                        }
                        need -= take;
                        from_at += take;
                        k += 1;
                    }
                    written += chunk;
                    src += chunk;
                    left -= chunk;
                }
            }
        }
        at += len;
    }
    Ok(Some(pieces.into_iter().map(|p| p.1).collect()))
}

/// The tables [`pieces`] takes for each byte of a delta: an operation's 32 bytes, up to 64 as its
/// table grows, and two pieces of 24 bytes, up to three times that while their table moves.
const PIECE_TABLES: usize = 64 + 2 * 24 * 3;

/// Pieces shorter than this on average are written from memory instead (iptv-org CSVs: 400-commit
/// jumps of about 40 bytes per operation decoded 2.3× slower as pieces).
pub(crate) const MIN_PIECE: usize = 64;

/// A varint at `pos`; most are one byte.
#[inline(always)]
fn varint(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    match data.get(*pos) {
        Some(&b) if b < 0x80 => {
            *pos += 1;
            Ok(u64::from(b))
        }
        _ => read(data, pos),
    }
}

/// [`varint`] read inline up to 4 bytes (lengths, offsets and distances in data up to 256 MiB),
/// longer ones (and faults) out of line: for the operations' loops, where calling `read_varint`
/// for the 3-4 byte offsets of large data took up to 5% more instructions.
#[inline(always)]
fn varint_hot(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    if let Some(&b) = data.get(*pos)
        && b < 0x80
    {
        *pos += 1;
        return Ok(u64::from(b));
    }
    let mut value = 0;
    for (i, &b) in data.get(*pos..).unwrap_or_default().iter().take(4).enumerate() {
        value |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            if i > 0 && b == 0 {
                break;
            }
            *pos += i + 1;
            return Ok(value);
        }
    }
    read(data, pos)
}

/// Appends `bytes`: short ones inline, where calling memcpy costs more than the copy.
#[inline(always)]
fn append(out: &mut crate::codec::Buf<'_>, bytes: &[u8]) {
    if bytes.len() <= SHORT {
        out.extend_with(bytes.len(), |k| bytes[k]);
    } else {
        out.extend_from_slice(bytes);
    }
}

const SHORT: usize = 16;

#[cfg(kani)]
pub(crate) fn kani_varint(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    varint(data, pos)
}

#[cfg(kani)]
pub(crate) fn kani_varint_hot(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    varint_hot(data, pos)
}
