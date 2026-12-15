//! Zstandard (RFC 8878) frames decoded without third-party code: what ndelta needs to look
//! inside `.zst` files and zstd-compressed packages.
//!
//! ```
//! // A frame of one raw block: "hello".
//! let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00, 0x29, 0x00, 0x00, b'h', b'e', b'l', b'l', b'o'];
//! assert_eq!(ndelta_zstd::decode(&frame, 1 << 20).unwrap(), b"hello");
//! ```
//!
//! The crate is `no_std` (it needs `alloc`).

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]
// Sizes and fields here are bounded by the format (blocks of at most 128 KiB, tables of at
// most 512 states): the casts between integer widths are deliberate.
#![allow(clippy::cast_possible_truncation)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

mod bits;
mod block;
mod enc;
mod fse;
mod huffman;
#[cfg(kani)]
mod proofs;
mod xxhash;

use alloc::vec::Vec;

pub use enc::{Libzstd, compress_after, compress_stream, compress_stream_threads, stream_memory, stream_starts_as};
#[cfg(any(test, ndelta_research))]
pub use enc::compress_stream_params;
pub use xxhash::xxh64;

/// Why data could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data ends inside a frame.
    Truncated,
    /// The data is not a valid zstd frame.
    Corrupt,
    /// The output would exceed the allowed size, or the memory for it cannot be allocated.
    TooLarge,
    /// A valid frame this decoder does not handle: one that needs a dictionary, or declares a
    /// window above 2 GiB.
    Unsupported,
    /// The content checksum does not match.
    Checksum,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Truncated => "zstd data is truncated",
            Self::Corrupt => "zstd data is corrupt",
            Self::TooLarge => "zstd output exceeds limit or out of memory",
            Self::Unsupported => "zstd frame is unsupported (needs a dictionary or window above 2 GiB)",
            Self::Checksum => "zstd content checksum does not match",
        })
    }
}

impl core::error::Error for Error {}

pub(crate) const MAGIC: u32 = 0xFD2F_B528;
/// Skippable frames have magic numbers `0x184D2A50` to `0x184D2A5F`.
const SKIPPABLE: u32 = 0x184D_2A50;
/// Largest block content.
pub(crate) const BLOCK_MAX: usize = 128 << 10;

fn u32_le(data: &[u8], at: usize) -> Result<u32, Error> {
    let b = data.get(at..at + 4).ok_or(Error::Truncated)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Decodes every frame in `data` (zstd frames and skippable frames, one after another, as the
/// zstd tool writes and reads them): their contents concatenated, at most `limit` bytes.
///
/// # Errors
///
/// Returns why the data is not a complete, valid sequence of frames of at most `limit` bytes.
pub fn decode(data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    // No frame at all is not a zstd stream (as libzstd has it).
    if data.is_empty() {
        return Err(Error::Truncated);
    }
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        at += decode_frame(&data[at..], limit, &mut out)?;
    }
    Ok(out)
}

/// Internal decode failure distinguishing allocation failure (`Oom`) from logical errors
/// without adding a parameter to `decode_frame_from` or `block::State`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fail {
    Error(Error),
    Oom,
}

impl Fail {
    fn into_error(self) -> Error {
        match self {
            Self::Error(e) => e,
            Self::Oom => Error::TooLarge,
        }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Self::Error(e)
    }
}

/// Decodes the frame at the start of `data`, appending its content to `out` (at most `limit`
/// bytes in all); returns the bytes the frame takes.
///
/// # Errors
///
/// As [`decode`].
pub fn decode_frame(data: &[u8], limit: usize, out: &mut Vec<u8>) -> Result<usize, Error> {
    decode_frame_from(data, limit, out, u64::MAX, false, &mut 0).map_err(Fail::into_error)
}

/// [`decode_frame`], also recording in `read` the input bytes walked before returning (a scan
/// counts them on failure: empty blocks leave `out` unchanged), setting `oom` when growing `out`
/// fails, and returning [`Error::Corrupt`] rather than [`Error::TooLarge`] when a declared content
/// size exceeds `most` (the 64-bit format limit).
///
/// # Errors
///
/// As [`decode`].
#[doc(hidden)]
pub fn decode_frame_walked(data: &[u8], (limit, most): (usize, u64), out: &mut Vec<u8>, (oom, read): (&mut bool, &mut usize)) -> Result<usize, Error> {
    decode_frame_from(data, limit, out, most, false, read).map_err(|e| match e {
        Fail::Error(e) => e,
        Fail::Oom => {
            *oom = true;
            Error::TooLarge
        }
    })
}

/// Decodes the zstd frame `data` whose matches may also reach into `prefix`, the content the
/// frame was compressed after (as `zstd --patch-from` does), as [`compress_after`] writes it
/// (its header as [`after_size`] takes it, every block giving a byte but an empty frame's one
/// last raw block): the content, at most `limit` bytes.
///
/// # Errors
///
/// As [`decode`], for the one frame.
#[allow(clippy::disallowed_methods)] // the prefix within the room reserved exactly first (`try_reserve_exact`)
pub fn decode_after(prefix: &[u8], data: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let size = usize::try_from(after_size(data)?).map_err(|_| Error::TooLarge)?;
    if size > limit {
        return Err(Error::TooLarge);
    }
    if size > (data.len() / 3 + 1).saturating_mul(BLOCK_MAX) {
        return Err(Error::Corrupt);
    }
    // Exact room for the prefix, declared content and block-copy slack, so `decode_frame_from`
    // does not reallocate and double `prefix`.
    let cap = prefix.len().checked_add(size).and_then(|n| n.checked_add(64)).ok_or(Error::TooLarge)?;
    let mut out = Vec::new();
    out.try_reserve_exact(cap).map_err(|_| Error::TooLarge)?;
    out.extend_from_slice(prefix);
    let used = decode_frame_from(data, limit.saturating_add(prefix.len()), &mut out, u64::MAX, true, &mut 0).map_err(Fail::into_error)?;
    if used != data.len() {
        return Err(Error::Corrupt);
    }
    Ok(out.split_off(prefix.len()))
}

/// The content size of `data` as [`decode_after`] takes it: one zstd frame (not a skippable
/// frame) with the header [`compress_after`] writes: single segment, no checksum, no
/// dictionary ID, and the content size in the field libzstd picks for it.
///
/// # Errors
///
/// Returns why the frame header is not such (`Corrupt` where it is valid zstd but not such).
pub fn after_size(data: &[u8]) -> Result<u64, Error> {
    if u32_le(data, 0)? != MAGIC || data.get(4).is_some_and(|d| d & 3 != 0) {
        return Err(Error::Corrupt);
    }
    let size = frame_header(data)?.content_size.ok_or(Error::Corrupt)?;
    // As compress_after writes it: single segment, no checksum, bit 4 clear, the content size
    // in the smallest field (8 bytes from 2^32 - 1 on, as libzstd has it).
    let w = u8::from(size >= 256) + u8::from(size >= 65_792) + u8::from(size >= 0xFFFF_FFFF);
    if data[4] != 0x20 | w << 6 {
        return Err(Error::Corrupt);
    }
    Ok(size)
}

/// The content size the zstd frame at the start of `data` declares, if it does.
///
/// # Errors
///
/// Returns why the frame header is not valid.
pub fn content_size(data: &[u8]) -> Result<Option<u64>, Error> {
    if u32_le(data, 0)? != MAGIC {
        return Err(Error::Corrupt);
    }
    Ok(frame_header(data)?.content_size)
}

/// [`decode_frame`] with matches reaching back to the start of `out` (`after`: to 0, with the
/// blocks [`compress_after`] writes, each giving a byte but an empty frame's one last raw block).
#[allow(clippy::disallowed_methods)] // within the room `make_room` made just before (C17)
fn decode_frame_from(data: &[u8], limit: usize, out: &mut Vec<u8>, most: u64, after: bool, read: &mut usize) -> Result<usize, Fail> {
    let magic = u32_le(data, 0)?;
    if magic & 0xFFFF_FFF0 == SKIPPABLE {
        let size = u32_le(data, 4)? as usize;
        let end = 8usize.checked_add(size).ok_or(Error::Corrupt)?;
        if end > data.len() {
            return Err(Error::Truncated.into());
        }
        return Ok(end);
    }
    if magic != MAGIC {
        return Err(Error::Corrupt.into());
    }
    let FrameHeader { mut at, window, content_size, checksum } = frame_header(data)?;
    let window = window.or(content_size).unwrap_or(0);
    let block_max = usize::try_from(window).unwrap_or(usize::MAX).min(BLOCK_MAX);
    let start = out.len();
    let refs = if after { 0 } else { start };
    if let Some(size) = content_size {
        if size > most {
            return Err(Error::Corrupt.into());
        }
        let size = usize::try_from(size).map_err(|_| Error::TooLarge)?;
        if start.checked_add(size).is_none_or(|end| end > limit) {
            return Err(Error::TooLarge.into());
        }
        // Every block takes at least its 3-byte header and gives at most `BLOCK_MAX` bytes: a
        // larger declared size is corrupt (and must not be reserved: a hostile frame's header
        // could ask for any size).
        if size > (data.len() / 3 + 1).saturating_mul(BLOCK_MAX) {
            return Err(Error::Corrupt.into());
        }
        // With slack for the block decoder's sixteen-byte copies, so that the last block
        // does not move the whole output.
        make_room(out, size.saturating_add(64)).ok_or(Fail::Oom)?;
    }
    // Blocks never write past the declared size (they would be corrupt): their room ends there.
    let cap = content_size.map_or(limit, |size| start + size as usize);
    // Past the room: corrupt where the frame declared its size (it is within the limit), too
    // large where the limit is the room.
    let room = |out: &[u8], more: usize| grow(out, more, cap).map_err(|e| if content_size.is_some() { Error::Corrupt } else { e });
    let mut state = block::State::new();
    loop {
        let h = data.get(at..at + 3).ok_or(Error::Truncated)?;
        let header = u32::from(h[0]) | u32::from(h[1]) << 8 | u32::from(h[2]) << 16;
        at += 3;
        *read = at;
        let last = header & 1 == 1;
        let size = (header >> 3) as usize;
        let before = out.len();
        match (header >> 1) & 3 {
            0 => {
                if size > block_max {
                    return Err(Error::Corrupt.into());
                }
                let raw = data.get(at..at + size).ok_or(Error::Truncated)?;
                room(out, size)?;
                make_room(out, size).ok_or(Fail::Oom)?;
                out.extend_from_slice(raw);
                at += size;
                *read = at;
            }
            1 => {
                if size > block_max {
                    return Err(Error::Corrupt.into());
                }
                let byte = *data.get(at).ok_or(Error::Truncated)?;
                room(out, size)?;
                make_room(out, size).ok_or(Fail::Oom)?;
                out.resize(out.len() + size, byte);
                at += 1;
                *read = at;
            }
            2 => {
                if size > block_max {
                    return Err(Error::Corrupt.into());
                }
                let body = data.get(at..at + size).ok_or(Error::Truncated)?;
                at += size;
                *read = at;
                if let Err(e) = state.decode_block(body, out, refs, cap, block_max) {
                    *read = at.saturating_add(state.literals.len()).saturating_add(state.zeroed);
                    return Err(if e == Fail::Error(Error::TooLarge) && content_size.is_some() { Fail::Error(Error::Corrupt) } else { e });
                }
            }
            _ => return Err(Error::Corrupt.into()),
        }
        // A 0x90 frame's blocks as compress_after writes them: each gives a byte, but an empty
        // frame's one last raw block.
        if after && out.len() == before && !(last && header & 6 == 0 && before == start) {
            return Err(Error::Corrupt.into());
        }
        if last {
            break;
        }
    }
    if content_size.is_some_and(|size| size != (out.len() - start) as u64) {
        return Err(Error::Corrupt.into());
    }
    if checksum {
        let stored = u32_le(data, at)?;
        at += 4;
        *read = at;
        if stored != xxh64(&out[start..], 0) as u32 {
            return Err(Error::Checksum.into());
        }
    }
    Ok(at)
}

/// Where each block of the frame at the start of `data` starts, compressed and decoded (for
/// research tools: `--cfg ndelta_research`).
#[cfg(any(test, ndelta_research))]
#[doc(hidden)]
#[must_use]
pub fn block_starts(data: &[u8]) -> Vec<(usize, usize)> {
    block_walk(data, usize::MAX).0
}

/// The sequences (literal length, match length, offset) of block `k` of the frame at the
/// start of `data` (for research tools: `--cfg ndelta_research`).
#[cfg(any(test, ndelta_research))]
#[doc(hidden)]
#[must_use]
pub fn block_sequences(data: &[u8], k: usize) -> Sequences {
    block_walk(data, k).1
}

/// A block's sequences: literal length, match length, offset.
#[cfg(any(test, ndelta_research))]
type Sequences = Vec<(u32, u32, usize)>;

#[cfg(any(test, ndelta_research))]
fn block_walk(data: &[u8], wanted: usize) -> (Vec<(usize, usize)>, Sequences) {
    let mut seqs = Vec::new();
    let out = block_walk_inner(data, wanted, &mut seqs);
    (out, seqs)
}

#[cfg(any(test, ndelta_research))]
#[allow(clippy::disallowed_methods)] // tests and research builds only: a frame's blocks walked
fn block_walk_inner(data: &[u8], wanted: usize, seqs: &mut Sequences) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let Ok(FrameHeader { mut at, .. }) = frame_header(data) else { return out };
    let mut state = block::State::new();
    state.record = true;
    let mut content = Vec::new();
    loop {
        let Some(h) = data.get(at..at + 3) else { return out };
        let header = u32::from(h[0]) | u32::from(h[1]) << 8 | u32::from(h[2]) << 16;
        let size = (header >> 3) as usize;
        out.push((at, content.len()));
        at += 3;
        match (header >> 1) & 3 {
            0 => {
                let Some(raw) = data.get(at..at + size) else { return out };
                content.extend_from_slice(raw);
                at += size;
            }
            1 => {
                let Some(&b) = data.get(at) else { return out };
                content.resize(content.len() + size, b);
                at += 1;
            }
            _ => {
                let Some(body) = data.get(at..at + size) else { return out };
                if state.decode_block(body, &mut content, 0, usize::MAX, BLOCK_MAX).is_err() {
                    return out;
                }
                if out.len() - 1 == wanted {
                    seqs.clone_from(&state.seqs);
                    return out;
                }
                at += size;
            }
        }
        if header & 1 == 1 {
            return out;
        }
    }
}

/// A frame header's fields: where the blocks start, the window and content sizes if given, and
/// whether a checksum follows.
struct FrameHeader {
    at: usize,
    window: Option<u64>,
    content_size: Option<u64>,
    checksum: bool,
}

fn frame_header(data: &[u8]) -> Result<FrameHeader, Error> {
    let descriptor = *data.get(4).ok_or(Error::Truncated)?;
    let fcs_flag = descriptor >> 6;
    let single_segment = descriptor & 0x20 != 0;
    let checksum = descriptor & 0x04 != 0;
    if descriptor & 0x08 != 0 {
        return Err(Error::Corrupt);
    }
    let dict_bytes = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let mut at = 5;
    let window = if single_segment {
        None
    } else {
        let w = *data.get(at).ok_or(Error::Truncated)?;
        at += 1;
        let base = 1u64 << (10 + (w >> 3));
        let window = base + (base / 8) * u64::from(w & 7);
        // libzstd decodes windows of at most 2 GiB; nothing writes larger ones.
        if window > 1 << 31 {
            return Err(Error::Unsupported);
        }
        Some(window)
    };
    let dict = data.get(at..at + dict_bytes).ok_or(Error::Truncated)?;
    if dict.iter().any(|&b| b != 0) {
        return Err(Error::Unsupported);
    }
    at += dict_bytes;
    let fcs_bytes = match fcs_flag {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let fcs = data.get(at..at + fcs_bytes).ok_or(Error::Truncated)?;
    let content_size = (!fcs.is_empty()).then(|| {
        let v = fcs.iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b));
        if fcs_bytes == 2 { v + 256 } else { v }
    });
    at += fcs_bytes;
    Ok(FrameHeader { at, window, content_size, checksum })
}

/// Makes room in `out` for `n` bytes more: as writing them would (`Vec`'s doubling), else by
/// half its capacity up to what a `Vec` holds, else by half that and so on (so that growth stays
/// amortized where a reallocation copies, up to what the allocator gives), else for the `n`
/// alone; `None` where it cannot grow. A write's own growth panics past what a `Vec` holds
/// ("capacity overflow": on 32-bit targets, doubling past 1 GiB) and aborts where the memory is
/// not given (C17). The half step alone asked past 4/3 GiB for more than a `Vec` holds, and
/// musl's `malloc` refuses 2 GiB less 4 KiB: every write then grew exactly (council round 13).
pub(crate) fn make_room(out: &mut Vec<u8>, n: usize) -> Option<()> {
    #[cfg(test)]
    if faults::due() {
        return None;
    }
    if out.try_reserve(n).is_err() {
        let mut more = (out.capacity() / 2).min(isize::MAX.unsigned_abs() - out.len());
        while more > n && out.try_reserve_exact(more).is_err() {
            more /= 2;
        }
        if more <= n {
            out.try_reserve_exact(n).ok()?;
        }
    }
    Some(())
}

/// Fault injection for unit tests: the `k`-th [`make_room`] on this thread fails.
#[cfg(test)]
pub(crate) mod faults {
    use core::cell::Cell;

    std::thread_local! {
        static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    pub(crate) fn fail(k: usize) {
        LEFT.with(|l| l.set(k));
    }

    pub(super) fn due() -> bool {
        LEFT.with(|l| match l.get() {
            usize::MAX => false,
            0 => {
                l.set(usize::MAX);
                true
            }
            k => {
                l.set(k - 1);
                false
            }
        })
    }
}

/// Checks that `out` may grow by `more` bytes within `limit`.
pub(crate) fn grow(out: &[u8], more: usize, limit: usize) -> Result<(), Error> {
    if out.len().checked_add(more).is_none_or(|end| end > limit) {
        return Err(Error::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod block_starts_tests {
    use super::*;

    #[test]
    fn block_starts_does_not_overflow_on_compressed_block() {
        // Minimal valid zstd frame with one compressed block (0 literals, 0 sequences).
        let minimal = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00, 0x15, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(decode(&minimal, 64), Ok(Vec::new()));
        assert_eq!(block_starts(&minimal), alloc::vec![(6, 0)]);

        // A real compressed stream with repeated bytes also produces a compressed block.
        let compressed = compress_stream(&[b'a'; 128], 3, Libzstd::V1_5_7).expect("level 3 stream");
        let starts = block_starts(&compressed);
        assert_eq!(starts.first().map(|&(_, dec)| dec), Some(0));
        // block_sequences(0) still returns the sequences of block 0 cleanly.
        assert_ne!(block_sequences(&compressed, 0).len(), 0);
    }

    /// Allocation failures set `oom` and keep `Error::TooLarge` even when `content_size` is
    /// declared, while logical limits leave `oom` false (council r20, Opus E1).
    #[test]
    fn decode_frame_walked_distinguishes_oom_from_logical_limit() {
        // Declared content size = 64, single raw block of 64 bytes.
        let mut declared = alloc::vec![0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 64, 0x01, 0x02, 0];
        declared.extend_from_slice(&[b'A'; 64]);
        let (mut oom, mut read, mut out) = (false, 0, Vec::new());
        assert_eq!(decode_frame_walked(&declared, (32, 1 << 20), &mut out, (&mut oom, &mut read)), Err(Error::TooLarge));
        assert!(!oom, "logical limit must not set oom");

        // OOM during declared content_size reservation.
        faults::fail(0);
        let (mut oom, mut read, mut out) = (false, 0, Vec::new());
        assert_eq!(decode_frame_walked(&declared, (1024, 1 << 20), &mut out, (&mut oom, &mut read)), Err(Error::TooLarge));
        assert!(oom, "allocation failure on declared frame must set oom");

        // OOM inside compressed block with declared content_size must stay TooLarge (not Corrupt).
        // Single-segment frame declaring content_size = 16 with one compressed block (16 RLE
        // literals, 0 sequences; body size 3 <= block_max 16).
        let compressed = [
            0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 16,
            (3 << 3) | 5, 0x00, 0x00,
            (16 << 3) | 1, b'h',
            0x00,
        ];
        assert_eq!(content_size(&compressed), Ok(Some(16)));
        // Fail the 2nd make_room call (1st is content_size header reserve, 2nd is inside block::sequences).
        faults::fail(1);
        let (mut oom, mut read, mut out) = (false, 0, Vec::new());
        assert_eq!(decode_frame_walked(&compressed, (4096, 1 << 20), &mut out, (&mut oom, &mut read)), Err(Error::TooLarge));
        assert!(oom, "allocation failure inside compressed block must set oom and stay TooLarge");
    }

    /// A sequence error after scratch resizing must truncate `out` and `literals`, strip `WILD`
    /// padding, and include the zeroed output scratch (`end - at`) in `walked` (council r20 Astra
    /// E1, council r21 Astra E2).
    #[test]
    fn decode_frame_walked_sequence_error_strips_scratch_padding() {
        // Compressed block: 1 raw literal ('A'), 1 sequence with RLE tables (ll=0, of=0, ml=0 ->
        // offset_value=1, match_len=3, lit_run=0) and bad offset (at=0 < offset=1 -> Corrupt
        // inside copy_sequence, right after resizing `out` to 1024 + 32 (`block_max = 1024` for
        // `wd = 0x00`) and `literals` to 1 + 32).
        // Header: magic + fhd=0x00 + wd=0x00 + block(last=1,type=2,size=8) = 0x45, 0, 0.
        // Body (8 bytes):
        //   literals: raw 1-byte header (size=1 -> 1<<3 = 0x08), literal b'A'
        //   sequences: count=1 (0x01), modes=0x54 (ll=RLE(1), of=RLE(1), ml=RLE(1)),
        //              ll_sym=0, of_sym=0, ml_sym=0, bitstream=0x01 (sentinel bit, 0 bits payload).
        let frame = [
            0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x00,
            (8 << 3) | 5, 0x00, 0x00,
            0x08, b'A',
            0x01, 0x54, 0x00, 0x00, 0x00, 0x01,
        ];
        let (mut oom, mut read, mut out) = (false, 0, Vec::new());
        assert_eq!(decode_frame_walked(&frame, (1 << 20, 1 << 20), &mut out, (&mut oom, &mut read)), Err(Error::Corrupt));
        assert!(!oom);
        assert_eq!(out.len(), 0, "scratch padding must be truncated on sequence error");
        assert_eq!(
            read,
            frame.len() + 1 + 1024,
            "walked must count frame + 1 literal + 1024 zeroed output scratch without WILD padding"
        );
    }
}
