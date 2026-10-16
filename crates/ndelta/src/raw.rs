//! Level 0: the fastest level's parse with its operations and literals written raw, for
//! decoding at the speed of copying.
//!
//! Entropy coding the literals one byte at a time is most of what decoding the other levels
//! costs: a serial chain of table lookups, about 10 ns per byte. Here a literal run is the bytes
//! themselves and an operation a varint or two, so the decoder only copies, as gdelta's does,
//! while the parse (cursor-relative copies from the base, copies from the new data) keeps the
//! delta about half the size of gdelta's.
//!
//! After the first byte ([`RAW_BYTE`]) and a varint with the new data's length come operations
//! until the new data is complete. Each starts with a varint `(len - 1) << 2 | kind`:
//! - kind 0: `len` literal bytes follow;
//! - kind 1: copy `len` bytes from the base at the cursor;
//! - kind 2: a zigzagged varint `d` follows; copy from the base at `cursor + d`;
//! - kind 3: a varint `dist` (at least 1) follows; copy from `dist` bytes back in the new data
//!   (overlapping copies repeat bytes).
//!
//! The cursor starts at 0 and moves to the end of every base copy.

use crate::codec::{Src, State};
use crate::encode::Ops;
use crate::{Error, read_varint, write_varint};

/// First byte of a level-0 delta.
pub(crate) const RAW_BYTE: u8 = 0x47;

const LITERALS: u64 = 0;
const AT_CURSOR: u64 = 1;
const BASE: u64 = 2;
const TARGET: u64 = 3;

/// Writes the delta for `ops`, whose base copies need not be exact: their differing bytes
/// become literals.
/// `parts` are the parses of consecutive windows of `new`, each with the base cursor it starts
/// from. The first `prefix` and last `suffix` bytes of `new` are known to equal the base's.
pub(crate) fn encode(
    base: &[u8],
    new: &[u8],
    parts: &[(usize, Ops)],
    (prefix, suffix): (usize, usize),
) -> Vec<u8> {
    let mut w = Writer {
        out: vec![RAW_BYTE],
        cursor: 0,
        literals: 0..0,
    };
    write_varint(&mut w.out, new.len() as u64);
    let mut st = State::at(0);
    let mut i = 0;
    let ops = parts.iter().flat_map(|(cursor, ops)| {
        ops.iter()
            .enumerate()
            .map(move |(k, &op)| (op, (k == 0).then_some(*cursor)))
    });
    for ((src, len), restart) in ops {
        // Each window's parse starts from its own state.
        if let Some(cursor) = restart {
            st = State::at(cursor);
        }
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
                        if same >= MIN_RAW_COPY || (same > 0 && k + same == len) {
                            w.base_copy(new, from + k, same);
                            k += same;
                        } else {
                            let run = same.max(1);
                            w.literal(new, i + k, run);
                            k += run;
                        }
                    }
                } else if let Src::Target(dist) = src {
                    w.target_copy(new, dist, len);
                }
                st.apply(src, len);
            }
        }
        i += len;
    }
    w.flush(new);
    w.out
}

/// Shorter exact stretches of an inexact base copy are written as literals.
const MIN_RAW_COPY: usize = 4;

struct Writer {
    out: Vec<u8>,
    cursor: usize,
    /// Literals not written yet, as a range of the new data (adjacent runs merge).
    literals: std::ops::Range<usize>,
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
            self.out.extend_from_slice(&new[run]);
            self.literals = 0..0;
        }
    }

    fn op(&mut self, kind: u64, len: usize) {
        write_varint(&mut self.out, ((len as u64 - 1) << 2) | kind);
    }

    fn base_copy(&mut self, new: &[u8], from: usize, len: usize) {
        self.flush(new);
        if from == self.cursor {
            self.op(AT_CURSOR, len);
        } else {
            self.op(BASE, len);
            // Offsets fit in 63 bits: inputs are slices.
            let d = from.wrapping_sub(self.cursor).cast_signed() as i64;
            write_varint(&mut self.out, ((d << 1) ^ (d >> 63)).cast_unsigned());
        }
        self.cursor = from + len;
    }

    fn target_copy(&mut self, new: &[u8], dist: usize, len: usize) {
        self.flush(new);
        self.op(TARGET, len);
        write_varint(&mut self.out, dist as u64);
    }
}

fn read(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
    Ok(value)
}

/// The length of the data a level-0 delta rebuilds.
pub(crate) fn decoded_len(delta: &[u8]) -> Result<usize, Error> {
    usize::try_from(read(delta, &mut 1)?).map_err(|_| Error::Corrupt)
}

/// Rebuilds the new data from a level-0 delta.
pub(crate) fn decode(base: &[u8], delta: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let mut pos = 1;
    let new_len = usize::try_from(read(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
    if new_len > limit {
        return Err(Error::TooLarge);
    }
    let threads = crate::threads_available().min(new_len / PARALLEL_SPLIT);
    if threads > 1 {
        return decode_parallel(base, delta, pos, new_len, threads);
    }
    let mut out = Vec::with_capacity(new_len.min(base.len().saturating_add(delta.len() << 8)));
    let mut cursor = 0usize;
    while out.len() < new_len {
        let tag = varint(delta, &mut pos)?;
        let len = usize::try_from(tag >> 2)
            .ok()
            .and_then(|l| l.checked_add(1))
            .filter(|&l| l <= new_len - out.len())
            .ok_or(Error::Corrupt)?;
        match tag & 3 {
            LITERALS => {
                let end = pos.checked_add(len).ok_or(Error::Corrupt)?;
                append(&mut out, delta.get(pos..end).ok_or(Error::Truncated)?);
                pos = end;
            }
            AT_CURSOR | BASE => {
                if tag & 3 == BASE {
                    let z = varint(delta, &mut pos)?;
                    let d = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    let d = isize::try_from(d).map_err(|_| Error::Corrupt)?;
                    cursor = cursor.checked_add_signed(d).ok_or(Error::Corrupt)?;
                }
                let end = cursor.checked_add(len).ok_or(Error::Corrupt)?;
                append(&mut out, base.get(cursor..end).ok_or(Error::Corrupt)?);
                cursor = end;
            }
            _ => {
                let dist = usize::try_from(varint(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
                let from = out.len().checked_sub(dist).filter(|_| dist > 0).ok_or(Error::Corrupt)?;
                if dist >= len {
                    out.extend_from_within(from..from + len);
                } else {
                    for k in 0..len {
                        out.push(out[from + k]);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Outputs of at least two such pieces are decoded on several threads, as gdelta's are (a
/// 50 MB tarball rebuilt in 3.2 ms by gdelta, 4.6 ms here on one thread).
const PARALLEL_SPLIT: usize = 4 << 20;

/// Where an operation's bytes come from.
#[derive(Clone, Copy)]
enum From {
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
    mut pos: usize,
    new_len: usize,
    threads: usize,
) -> Result<Vec<u8>, Error> {
    let mut ops: Vec<(usize, usize, From)> = Vec::new();
    let (mut at, mut cursor) = (0usize, 0usize);
    while at < new_len {
        let tag = varint(delta, &mut pos)?;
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
                from
            }
            AT_CURSOR | BASE => {
                if tag & 3 == BASE {
                    let z = varint(delta, &mut pos)?;
                    let d = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    let d = isize::try_from(d).map_err(|_| Error::Corrupt)?;
                    cursor = cursor.checked_add_signed(d).ok_or(Error::Corrupt)?;
                }
                let end = cursor.checked_add(len).filter(|&e| e <= base.len()).ok_or(Error::Corrupt)?;
                let from = From::Base(cursor);
                cursor = end;
                from
            }
            _ => {
                let dist = usize::try_from(varint(delta, &mut pos)?).map_err(|_| Error::Corrupt)?;
                if dist == 0 || dist > at {
                    return Err(Error::Corrupt);
                }
                From::Back(dist)
            }
        };
        ops.push((at, len, from));
        at += len;
    }
    let mut out = vec![0u8; new_len];
    let per = new_len.div_ceil(threads);
    std::thread::scope(|scope| {
        let mut rest: &mut [u8] = &mut out;
        let (mut done, mut first) = (0, 0);
        for t in 1..=threads {
            // Parts end where an operation starts.
            let last = ops.partition_point(|o| o.0 < (t * per).min(new_len));
            let stop = ops.get(last).map_or(new_len, |o| o.0);
            let (part, tail) = std::mem::take(&mut rest).split_at_mut(stop - done);
            let (mine, start) = (&ops[first..last], done);
            scope.spawn(move || {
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
    });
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

/// Appends `bytes`: short ones inline, where calling memcpy costs more than the copy.
#[inline(always)]
fn append(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() <= SHORT {
        out.extend(bytes.iter().copied());
    } else {
        out.extend_from_slice(bytes);
    }
}

const SHORT: usize = 16;
