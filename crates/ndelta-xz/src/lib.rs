//! xz streams for ndelta: decoding, and encoding that writes what liblzma (XZ Utils 5.8)
//! writes for the same preset, check and block size, so that a delta can rebuild an xz file
//! from its contents.
//!
//! Only the LZMA2 filter is supported (what the xz tools' presets use).

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]
#![deny(unsafe_code)]
// Sizes and positions are bounded by the format (LZMA2 chunks of at most 2 MiB, positions in
// a block below 4 GiB): the casts between integer widths here are deliberate.
#![allow(clippy::cast_possible_truncation)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

use alloc::vec;
use alloc::vec::Vec;

pub mod check;
mod decode;
mod encode;
mod lzma;
mod mf;
#[cfg(kani)]
mod proofs;
mod rc;

/// The xz stream header magic.
const HEADER_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];
/// The xz stream footer magic.
const FOOTER_MAGIC: [u8; 2] = *b"YZ";
/// The LZMA2 filter's id.
const LZMA2: u64 = 0x21;

/// Integrity check ids.
pub mod checks {
    /// No check.
    pub const NONE: u8 = 0;
    /// CRC32.
    pub const CRC32: u8 = 1;
    /// CRC64 (the xz tools' default).
    pub const CRC64: u8 = 4;
    /// SHA-256.
    pub const SHA256: u8 = 10;
}

/// The size of a check with id `check` (also of those this crate cannot verify).
fn check_size(check: u8) -> usize {
    match check {
        0 => 0,
        1..=3 => 4,
        4..=6 => 8,
        7..=9 => 16,
        10..=12 => 32,
        _ => 64,
    }
}

/// The bytes a block of `len` bytes (at least one) takes of a stream with a check of id `check`
/// at least, its header with sizes (`sized`: blocks of a block size) or without (council round
/// 10: Sol M1: a floor of 22 bytes and the check for every length was too low for blocks of 5
/// bytes, stored in 9): [`block_taking`] its LZMA2 data at the least it can be. That is exact for
/// a block of at most 5 bytes, always stored: a chunk's header of 3, the text and the end marker.
/// A longer block takes a stored chunk of the same at least, or a coded one of 12 and the end
/// marker: a header of 6 with the properties and the range coder's 6 at least, its flush of 5
/// and a shift before it (council round 11: Neon M1: the first literal's nine bits at fresh
/// probabilities leave less than its range's top); two chunks or more take more than either.
fn block_least(len: usize, check: u8, sized: bool) -> usize {
    block_taking(1 + len.saturating_add(3).min(12), len, check, sized)
}

/// The bytes a block of `len` bytes whose LZMA2 data takes `data` bytes takes of a stream with a
/// check of id `check` at least: its header, the data, padded to a multiple of four, its check,
/// and its index record (its unpadded size and `len`). The header is 12 bytes without sizes;
/// with them (`sized`) it is at least the stored block's, its sizes the block's bound and `len`:
/// a coded block's is sized for the block size and its bound, no less (council round 11: Sol
/// M1: 16 bytes from blocks of 128 bytes on, not 12).
fn block_taking(data: usize, len: usize, check: u8, sized: bool) -> usize {
    let header = if sized { (9 + varint_len(lzma2_bound(len as u64)) + varint_len(len as u64)).next_multiple_of(4) } else { 12 };
    let unpadded = (header + data).saturating_add(check_size(check));
    (header + data).next_multiple_of(4).saturating_add(check_size(check)).saturating_add(varint_len(unpadded as u64) + varint_len(len as u64))
}

/// The bytes a stream of `plain_len` bytes in blocks of `size` (at least one) takes at least:
/// [`block_least`] summed over its blocks, those of `size` and the last, shorter one; and the
/// stream's own bytes, its header and footer of 12 each and its index's indicator, count of
/// blocks and CRC (council round 11: Sol M1), the index's padding at its least, none: the
/// records' widths are known only as the blocks are coded (saturating).
fn stream_least(plain_len: usize, size: usize, check: u8, sized: bool) -> usize {
    let last = match plain_len % size {
        0 => 0,
        rest => block_least(rest, check, sized),
    };
    let own = 12 + 1 + varint_len(plain_len.div_ceil(size) as u64) + 4 + 12;
    (plain_len / size).saturating_mul(block_least(size, check, sized)).saturating_add(last).saturating_add(own)
}

/// The check of `data` with id `check`, if supported.
fn check_of(check: u8, data: &[u8]) -> Option<Vec<u8>> {
    Some(match check {
        checks::NONE => Vec::new(),
        checks::CRC32 => check::crc32(0, data).to_le_bytes().to_vec(),
        checks::CRC64 => check::crc64(0, data).to_le_bytes().to_vec(),
        checks::SHA256 => check::sha256(data).to_vec(),
        _ => return None,
    })
}

/// Reads a multibyte integer (7 bits per byte, low first, at most 9 bytes).
fn read_varint(data: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..9 {
        let byte = *data.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            // No unneeded zero bytes at the end.
            return (byte != 0 || i == 0).then_some(value);
        }
    }
    None
}

/// Appends a multibyte integer.
#[allow(clippy::disallowed_methods)] // ten bytes a value at most (its callers' room)
fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Makes room in `out` for `n` bytes more: as writing them would (`Vec`'s doubling), else as
/// [`make_room_past_doubling`]; `None` where it cannot grow. A write's own growth panics past
/// what a `Vec` holds ("capacity overflow": on 32-bit targets, doubling past 1 GiB) and aborts
/// where the memory is not given (C16).
fn make_room(out: &mut Vec<u8>, n: usize) -> Option<()> {
    #[cfg(test)]
    if faults::due() {
        return None;
    }
    if out.try_reserve(n).is_err() {
        make_room_past_doubling(out, n)?;
    }
    Some(())
}

/// Fault injection for unit tests: the `k`-th [`make_room`] on this thread fails.
#[cfg(test)]
mod faults {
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

/// Makes room in `out` for `n` bytes more where doubling it cannot: by half its capacity up to
/// what a `Vec` holds, else by half that and so on (so that growth stays amortized where a
/// reallocation copies, up to what the allocator gives), else for the `n` alone; `None` where it
/// cannot grow (C17). The half step alone asked past 4/3 GiB for more than a `Vec` holds, and
/// musl's `malloc` refuses 2 GiB less 4 KiB: every write then grew exactly (council round 13).
fn make_room_past_doubling(out: &mut Vec<u8>, n: usize) -> Option<()> {
    let mut more = (out.capacity() / 2).min(isize::MAX.unsigned_abs() - out.len());
    while more > n && out.try_reserve_exact(more).is_err() {
        more /= 2;
    }
    if more <= n {
        out.try_reserve_exact(n).ok()?;
    }
    Some(())
}

/// Writes `bytes` to `out`, growing it as [`make_room`] does.
#[allow(clippy::disallowed_methods)] // within the room just made
pub(crate) fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    make_room(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Some(())
}

/// Makes room in `out` for `n` bytes more written a few at a time (at most 6, `out` holding 64
/// at least), as those writes would: by doubling, as often as they need, else as
/// [`make_room_past_doubling`]; `None` where it cannot grow.
fn make_room_by_doubling(out: &mut Vec<u8>, n: usize) -> Option<()> {
    while out.capacity() - out.len() < n {
        // Room for one byte past the capacity: doubled, as a write at the capacity doubles it.
        if out.try_reserve(out.capacity() - out.len() + 1).is_err() {
            return make_room_past_doubling(out, n);
        }
    }
    Some(())
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Decodes the xz stream at the start of `data`: the bytes it takes and its contents, if it
/// is a complete, valid stream (LZMA2 only, a check this crate knows) of at most `limit`
/// bytes of contents.
#[must_use]
pub fn decode(data: &[u8], limit: usize) -> Option<(usize, Vec<u8>)> {
    decode_within(data, limit, &mut false)
}

/// As [`decode`], setting `over` where the stream's contents run past `limit` (an LZMA2 chunk
/// would take them past it) or the memory for them cannot be allocated, not where they are
/// otherwise invalid.
#[must_use]
pub fn decode_within(data: &[u8], limit: usize, over: &mut bool) -> Option<(usize, Vec<u8>)> {
    let mut out = Vec::new();
    let mut hit = 0u8;
    let len = decode_into(data, limit, &mut hit, &mut out, &mut 0);
    *over |= hit != 0;
    Some((len?, out))
}

/// [`decode_within`] into `out` (empty), which holds what was decoded where the stream is none
/// and `read` holds the input bytes walked (a scan counts both: a candidate that is no stream
/// was decoded again from each one inside it, including empty blocks that leave `out` empty);
/// `over` sets bit 0 on logical `limit` and bit 1 when growing `out` fails.
#[doc(hidden)]
#[must_use]
#[inline(never)]
#[allow(clippy::too_many_lines)]
pub fn decode_into(data: &[u8], limit: usize, over: &mut u8, out: &mut Vec<u8>, read: &mut usize) -> Option<usize> {
    let header = data.get(..12)?;
    if header[..6] != HEADER_MAGIC || header[6] != 0 || header[7] > 0x0f {
        return None;
    }
    if check::crc32(0, &header[6..8]) != u32_at(header, 8)? {
        return None;
    }
    let check = header[7];
    let check_len = check_size(check);
    let mut at = 12;
    let mut blocks = 0u64;
    loop {
        let size_byte = *data.get(at)?;
        if size_byte == 0 {
            break;
        }
        let header_len = (usize::from(size_byte) + 1) * 4;
        let block_header = data.get(at..at + header_len)?;
        *read = at + header_len;
        if check::crc32(0, &block_header[..header_len - 4]) != u32_at(block_header, header_len - 4)? {
            return None;
        }
        // The fields, without the CRC (parsing must not run into it).
        let block_header = &block_header[..header_len - 4];
        let flags = block_header[1];
        // One filter (LZMA2), no reserved bits.
        if flags & 0x3f != 0 {
            return None;
        }
        let mut h = 2;
        let compressed_size = (flags & 0x40 != 0).then(|| read_varint(block_header, &mut h)).flatten();
        if flags & 0x40 != 0 && compressed_size.is_none() {
            return None;
        }
        let uncompressed_size = (flags & 0x80 != 0).then(|| read_varint(block_header, &mut h)).flatten();
        if flags & 0x80 != 0 && uncompressed_size.is_none() {
            return None;
        }
        if read_varint(block_header, &mut h)? != LZMA2 || read_varint(block_header, &mut h)? != 1 {
            return None;
        }
        let dict_byte = *block_header.get(h)?;
        h += 1;
        if dict_byte > 40 || block_header[h..].iter().any(|&b| b != 0) {
            return None;
        }
        at += header_len;
        let start = out.len();
        let mut lzma = decode::Lzma2Decoder::new();
        let done = lzma.decode(data.get(at..)?, out, limit, over);
        *read = at + lzma.read;
        let used = done?;
        if compressed_size.is_some_and(|c| c != used as u64)
            || uncompressed_size.is_some_and(|u| u != (out.len() - start) as u64)
        {
            return None;
        }
        at += used;
        // Block padding to a multiple of four.
        while (at - 12) % 4 != 0 {
            let b = *data.get(at)?;
            at += 1;
            *read = at;
            if b != 0 {
                return None;
            }
        }
        let stored = data.get(at..at + check_len)?;
        at += check_len;
        *read = at;
        if stored != check_of(check, &out[start..])?.as_slice() {
            return None;
        }
        blocks += 1;
    }
    // The index: each record against its block's sizes, read again from the block's header and
    // its chunks' headers (a table of them took 16 bytes for each block of 12 bytes and more).
    let index_start = at;
    at += 1;
    if read_varint(data, &mut at)? != blocks {
        return None;
    }
    let mut block = 12;
    for _ in 0..blocks {
        let header_len = (usize::from(*data.get(block)?) + 1) * 4;
        let (used, plain) = lzma2_sizes(data, block + header_len)?;
        let unpadded = header_len + used + check_len;
        if read_varint(data, &mut at)? != unpadded as u64 || read_varint(data, &mut at)? != plain as u64 {
            return None;
        }
        block += (header_len + used).next_multiple_of(4) + check_len;
    }
    while (at - index_start) % 4 != 0 {
        if *data.get(at)? != 0 {
            return None;
        }
        at += 1;
    }
    if check::crc32(0, data.get(index_start..at)?) != u32_at(data, at)? {
        return None;
    }
    at += 4;
    let index_len = at - index_start;
    // The footer.
    let footer = data.get(at..at + 12)?;
    if check::crc32(0, &footer[4..10]) != u32_at(footer, 0)?
        || (u64::from(u32_at(footer, 4)?) + 1) * 4 != index_len as u64
        || footer[8..10] != header[6..8]
        || footer[10..12] != FOOTER_MAGIC
    {
        return None;
    }
    Some(at + 12)
}

/// The bytes the LZMA2 data at `start` of `data` takes and the bytes it decodes to, from its
/// chunks' headers (for data [`decode_within`] decoded: those are what decoding it gives).
fn lzma2_sizes(data: &[u8], start: usize) -> Option<(usize, usize)> {
    let (mut at, mut plain) = (start, 0);
    loop {
        let control = *data.get(at)?;
        let size = |k: usize| Some(usize::from(u16::from_be_bytes([*data.get(at + k)?, *data.get(at + k + 1)?])) + 1);
        match control {
            0 => return Some((at + 1 - start, plain)),
            1 | 2 => {
                let n = size(1)?;
                (at, plain) = (at + 3 + n, plain + n);
            }
            0x80.. => {
                let unpacked = (usize::from(control & 0x1f) << 16) + size(1)?;
                at += 5 + usize::from(control >= 0xc0) + size(3)?;
                plain += unpacked;
            }
            _ => return None,
        }
    }
}

/// How an xz stream is made: the xz tools' preset (0–9) and extreme flag, the check, and
/// the block size of their multithreaded encoder (0: the single-threaded encoder's one block
/// without sizes in its header).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// Preset level, 0–9.
    pub level: u8,
    /// The extreme flag (`-e`).
    pub extreme: bool,
    /// Check id (see [`checks`]).
    pub check: u8,
    /// Uncompressed bytes per block of the multithreaded encoder; 0 for single-threaded.
    pub block_size: u64,
}

/// Bytes a varint of `value` takes.
fn varint_len(value: u64) -> usize {
    let mut len = 1;
    let mut v = value >> 7;
    while v != 0 {
        len += 1;
        v >>= 7;
    }
    len
}

/// liblzma's bound on an LZMA2 stream of `size` bytes (every 64 KiB chunk stored).
fn lzma2_bound(size: u64) -> u64 {
    size.saturating_add(size.div_ceil(encode::CHUNK_MAX as u64) * 3).saturating_add(1)
}

/// liblzma's bound on a block of `size` bytes (`lzma_block_buffer_bound`).
fn block_bound(size: u64) -> u64 {
    // Headers: block header with two 9-byte sizes and a 3-byte filter, check of 64 bytes.
    const HEADERS_BOUND: u64 = (1 + 1 + 2 * 9 + 3 + 4 + 64 + 3) & !3;
    HEADERS_BOUND.saturating_add(lzma2_bound(size).saturating_add(3) & !3)
}

/// A block header: with the sizes given, padded to `size` bytes (0: as small as possible).
#[allow(clippy::disallowed_methods)] // a check (32 bytes at most), varints, a block header (1,024 bytes at most)
fn block_header(compressed: Option<u64>, uncompressed: Option<u64>, dict_byte: u8, size: usize) -> Vec<u8> {
    let natural = 2 + compressed.map_or(0, varint_len) + uncompressed.map_or(0, varint_len) + 3 + 4;
    let size = if size == 0 { (natural + 3) & !3 } else { size };
    let mut h = vec![(size / 4 - 1) as u8, 0];
    if let Some(c) = compressed {
        write_varint(&mut h, c);
        h[1] |= 0x40;
    }
    if let Some(u) = uncompressed {
        write_varint(&mut h, u);
        h[1] |= 0x80;
    }
    h.extend_from_slice(&[LZMA2 as u8, 1, dict_byte]);
    h.resize(size - 4, 0);
    let crc = check::crc32(0, &h);
    h.extend_from_slice(&crc.to_le_bytes());
    h
}

/// Encodes `plain` as the xz tools would with `params` (liblzma 5.8's output, byte for
/// byte); `None` for a check this crate does not compute.
#[must_use]
pub fn encode(plain: &[u8], params: Params) -> Option<Vec<u8>> {
    encode_threads(plain, params, (1, usize::MAX), usize::MAX)
}

/// [`encode`], with the blocks of a multithreaded stream coded on up to `threads` threads,
/// fewer where their tables would take more than `memory` bytes (the output is the same;
/// without the `std` feature on one thread); `None` also for a stream of more than `limit`
/// bytes, given up on one thread as soon as a block or chunk is past them, on several as soon as
/// the blocks coded are.
#[must_use]
pub fn encode_threads(plain: &[u8], params: Params, (threads, memory): (usize, usize), limit: usize) -> Option<Vec<u8>> {
    let options = encode::Options::preset(params.level, params.extreme);
    encode_with(plain, options, (params.check, params.block_size), threads_within(plain.len(), params, threads, memory), limit)
}

/// The bytes [`encode_threads`] on one thread allocates for `plain_len` bytes with `params`
/// besides a stream of at most `limit` bytes: a block's tables (none for blocks of at most 5
/// bytes), its LZMA2 data and the blocks' index records.
#[must_use]
pub fn encode_memory(plain_len: usize, params: Params, limit: usize) -> usize {
    let block = match usize::try_from(params.block_size) {
        Ok(0) | Err(_) => plain_len,
        Ok(size) => plain_len.min(size),
    };
    // The index records as before the floor of a block counted its check (council round 9: Sol M1):
    // a container compares this with its memory limit before the stream is made, and a smaller
    // estimate would answer `Corrupt` where it answers `TooLarge`; it differs only for streams
    // past the limit.
    encode::memory(encode::Options::preset(params.level, params.extreme), block).saturating_add(data_room(block, limit)).saturating_add(index_records(plain_len, block, limit, 20) * 16)
}

/// The most LZMA2 data of a block of `len` bytes takes, given up on past `limit`: chunks of 7
/// bytes of header at most, each but the last holding 58 KiB at least (stored ones a little less
/// than 64 KiB, coded ones to 64 KiB of data), and the end marker; a chunk past the limit at most.
fn data_room(len: usize, limit: usize) -> usize {
    len.saturating_add(len / 8192).saturating_add(16).min(limit.saturating_add(1 << 17))
}

/// The index records a stream of `plain_len` bytes in blocks of `block` takes room for: one a
/// block, as many as a stream of at most `limit` bytes holds (a block takes `floor` bytes at
/// least).
fn index_records(plain_len: usize, block: usize, limit: usize, floor: usize) -> usize {
    plain_len.div_ceil(block.max(1)).min(limit / floor + 1)
}

/// The threads [`encode_threads`] codes `plain_len` bytes on: up to `threads`, as many as the
/// match finders' tables of a block each fit in `memory`, at least one.
fn threads_within(plain_len: usize, params: Params, threads: usize, memory: usize) -> usize {
    let options = encode::Options::preset(params.level, params.extreme);
    let per_block = mf::MatchFinder::memory(options.mf, options.dict_size, plain_len.min(usize::try_from(params.block_size).unwrap_or(usize::MAX).max(1)));
    threads.min(memory / per_block.max(1)).max(1)
}

/// The dictionary size byte of the LZMA2 filter [`encode`] writes at a preset.
#[must_use]
pub fn preset_dict_byte(level: u8, extreme: bool) -> u8 {
    encode::Options::preset(level, extreme).dict_byte()
}

/// The dictionary size byte of the LZMA2 filter in the first block header of the xz `stream`.
#[must_use]
pub fn first_block_dict_byte(stream: &[u8]) -> Option<u8> {
    let at = 12;
    let header_len = (usize::from(*stream.get(at)?) + 1) * 4;
    let header = stream.get(at..at + header_len.checked_sub(4)?)?;
    let flags = *header.get(1)?;
    let mut h = 2;
    if flags & 0x40 != 0 {
        read_varint(header, &mut h)?;
    }
    if flags & 0x80 != 0 {
        read_varint(header, &mut h)?;
    }
    if read_varint(header, &mut h)? != LZMA2 || read_varint(header, &mut h)? != 1 {
        return None;
    }
    header.get(h).copied()
}

/// Whether blocks are coded on several threads: not on WebAssembly without atomics, which has no
/// threads (spawning one panics); the blocks are then coded one by one, the same.
#[cfg(feature = "std")]
const PARALLEL: bool = !cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

/// [`encode`] with LZMA2 options of any preset.
#[allow(clippy::too_many_lines)]
#[allow(clippy::disallowed_methods)] // the header into the room made first, a record a block (as many as the preflight counted), every other write within the room `put`, `make_room` or `make_room_by_doubling` made just before
fn encode_with(plain: &[u8], options: encode::Options, (check, block_size): (u8, u64), threads: usize, limit: usize) -> Option<Vec<u8>> {
    let params = Params { level: 0, extreme: false, check, block_size };
    check_of(check, b"")?;
    let check = params.check;
    // The limit is at most what a `Vec` holds: the threads stop once the blocks coded are past it
    // (council round 11: Neon M1: on a 32-bit target, under a limit past it, they coded and held
    // every block of a stream past it); room for a block's data is made at once under a limit of
    // the caller's only, as before.
    let (room, limit) = (limit != usize::MAX, limit.min(isize::MAX.unsigned_abs()));
    // The blocks: one, or of the block size.
    let size = if params.block_size == 0 { plain.len() } else { usize::try_from(params.block_size).ok()? }.max(1);
    let count = plain.len().div_ceil(size);
    // The stream takes `least` bytes at least (`stream_least`, 22 and the check a block at least,
    // and its own bytes): blocks that cannot fit the limit are refused before anything is
    // allocated (council round 7: Sol M1, Neon M1: a table of 24 bytes a block was allocated for
    // blocks of one byte before anything was checked). The limit is at
    // most what a `Vec` holds, so the index records (16 bytes a block) and the threads' table
    // (three words a block) never ask for more than that (council round 8: Sol M3: the index
    // records were 20 bytes a block past the floor of 20, gigabytes for a stream past the limit,
    // and a capacity overflow on 32-bit targets; council round 9: Sol M1: blocks of one byte with
    // SHA-256, 54 bytes each, under 22 bytes a block of the limit; council round 10: Sol M1: blocks
    // of 5 bytes with SHA-256, 58 bytes each, under 54: hundreds of MiB of tables, every block
    // coded and held; council round 11: Neon M1, Sol M1: blocks of 9 bytes, 62 bytes each, under
    // 58; the stream's own 33 bytes; headers of 16 bytes, not 12).
    let sized = params.block_size != 0;
    let least = stream_least(plain.len(), size, check, sized);
    if least > limit {
        return None;
    }
    let mut out = Vec::with_capacity((plain.len() / 3 + 64).min(1 << 20));
    out.extend_from_slice(&HEADER_MAGIC);
    let flags = [0, check];
    out.extend_from_slice(&flags);
    out.extend_from_slice(&check::crc32(0, &flags).to_le_bytes());
    let mut records = Vec::with_capacity(index_records(plain.len(), size, limit, block_least(size, check, sized)));
    #[cfg(not(feature = "std"))]
    let _ = (threads, count);
    // The blocks' LZMA2 data, coded independently (on one thread each as it is written): by the
    // threads, `Some` (its data, or `None` past the limit, not coded again: council round 5, Sol
    // L1); else here.
    let mut datas: Vec<Option<Option<Vec<u8>>>> = Vec::new();
    #[cfg(feature = "std")]
    if PARALLEL && threads > 1 && count > 1 {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        datas = vec![None; count];
        let next = AtomicUsize::new(0);
        // At most the stream: its least (`least`), and for each block coded what its data takes
        // past that (if the block is stored instead, its bound, more than its text); and whether
        // one was past the limit alone. Once past it, so is the
        // stream, and no block more is coded (council round 6: Sol M3: every block of an input
        // was coded and held before the stream was refused; council round 10: Sol M1: the blocks'
        // headers, checks and records were not counted; council round 11: nor the stream's own
        // bytes).
        let (held, past) = (AtomicUsize::new(least), AtomicBool::new(false));
        let results = std::sync::Mutex::new(&mut datas);
        let work = || {
            // One encoder a thread, from block to block (C12).
            let mut kept = None;
            while !past.load(Relaxed) && held.load(Relaxed) <= limit {
                let k = next.fetch_add(1, Relaxed);
                let Some(piece) = plain.chunks(size).nth(k) else { break };
                let data = encode::lzma2(piece, options, limit, false, &mut kept);
                match &data {
                    Some(data) => {
                        let len = piece.len();
                        let more = block_taking(data.len().min(lzma2_bound(len as u64) as usize), len, check, sized).saturating_sub(block_least(len, check, sized));
                        // Past `usize::MAX` (the sum wraps), past the limit.
                        if held.fetch_add(more, Relaxed).checked_add(more).is_none() {
                            past.store(true, Relaxed);
                        }
                    }
                    None => past.store(true, Relaxed),
                }
                if let Ok(mut results) = results.lock() {
                    results[k] = Some(data);
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..threads.min(count) {
                // No thread more once the stream is past the limit; a thread the system does not
                // start: this one works beside those running.
                if past.load(Relaxed) || held.load(Relaxed) > limit {
                    break;
                }
                if std::thread::Builder::new().spawn_scoped(scope, work).is_err() {
                    work();
                    break;
                }
            }
        });
        if past.into_inner() || held.into_inner() > limit {
            return None;
        }
    }
    // The encoder, from block to block (C12); dropped where the stream grows and after the last
    // block, so that the stream never grows beside its tables (as before, when each block's
    // encoder was dropped at its end).
    let mut kept = None;
    for (k, piece) in plain.chunks(size).enumerate() {
        if out.len() > limit {
            return None;
        }
        let start = out.len();
        let data = match datas.get_mut(k).and_then(Option::take) {
            Some(coded) => coded?,
            None => encode::lzma2(piece, options, limit, room, &mut kept)?,
        };
        if k + 1 == count {
            kept = None;
        }
        let check_len = check_size(check);
        // The multithreaded encoder sizes the header for the largest block before coding,
        // and stores a block that does not fit its buffer.
        let (header, stored) = if params.block_size == 0 {
            (block_header(None, None, options.dict_byte(), 0), false)
        } else {
            let bound = block_bound(params.block_size);
            let header_len = block_header(Some(bound), Some(params.block_size), 0, 0).len();
            if (header_len + ((data.len() + 3) & !3) + check_len) as u64 > bound {
                (block_header(Some(lzma2_bound(piece.len() as u64)), Some(piece.len() as u64), 0, 0), true)
            } else {
                (block_header(Some(data.len() as u64), Some(piece.len() as u64), options.dict_byte(), header_len), false)
            }
        };
        // The whole block against the limit before it is written (past it, the stream is too
        // large: `out` grows no further than the limit).
        let compressed = if stored { lzma2_bound(piece.len() as u64) as usize } else { data.len() };
        let block_len = (header.len() + compressed).next_multiple_of(4) + check_len;
        if out.len() + block_len > limit {
            return None;
        }
        if out.capacity() - out.len() < block_len {
            kept = None;
        }
        let header_len = header.len();
        // Each write grows `out` as it would itself, or else exactly; `None` where it cannot grow
        // (C16: on 32-bit targets, a stream past 1 GiB panicked: "capacity overflow").
        put(&mut out, &header)?;
        if stored {
            for (i, chunk) in piece.chunks(encode::CHUNK_MAX).enumerate() {
                put(&mut out, &[if i == 0 { 1 } else { 2 }])?;
                put(&mut out, &((chunk.len() - 1) as u16).to_be_bytes())?;
                put(&mut out, chunk)?;
            }
            put(&mut out, &[0])?;
        } else {
            put(&mut out, &data)?;
        }
        let padding = (out.len() - start).wrapping_neg() & 3;
        make_room(&mut out, padding)?;
        while (out.len() - start) % 4 != 0 {
            out.push(0);
        }
        put(&mut out, &check_of(check, piece)?)?;
        records.push(((header_len + compressed + check_len) as u64, piece.len() as u64));
    }
    // The index and the footer, against the limit before they are written.
    let index_len = records.iter().fold(1 + varint_len(records.len() as u64), |n, r| n + varint_len(r.0) + varint_len(r.1));
    if out.len() + index_len.next_multiple_of(4) + 16 > limit {
        return None;
    }
    make_room_by_doubling(&mut out, index_len.next_multiple_of(4) + 4)?;
    let index_start = out.len();
    out.push(0);
    write_varint(&mut out, records.len() as u64);
    for &(unpadded, uncompressed) in &records {
        write_varint(&mut out, unpadded);
        write_varint(&mut out, uncompressed);
    }
    while (out.len() - index_start) % 4 != 0 {
        out.push(0);
    }
    let crc = check::crc32(0, &out[index_start..]);
    out.extend_from_slice(&crc.to_le_bytes());
    let backward = ((out.len() - index_start) / 4 - 1) as u32;
    // The footer.
    let mut footer = Vec::with_capacity(12);
    footer.extend_from_slice(&backward.to_le_bytes());
    footer.extend_from_slice(&flags);
    make_room_by_doubling(&mut out, 12)?;
    out.extend_from_slice(&check::crc32(0, &footer).to_le_bytes());
    out.extend_from_slice(&footer);
    out.extend_from_slice(&FOOTER_MAGIC);
    (out.len() <= limit).then_some(out)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod threads_tests {
    use super::*;

    /// At the high presets each thread's tables take hundreds of MiB: 1 GiB holds one, more
    /// memory more threads.
    #[test]
    fn memory_bounds_the_threads() {
        let params = Params { level: 9, extreme: false, check: 1, block_size: 1 << 28 };
        assert_eq!(threads_within(1 << 30, params, 8, 1 << 30), 1);
        // Four threads' tables (about 2.3 GB) fit in any address space.
        assert_eq!(threads_within(1 << 30, params, 4, usize::MAX), 4);
        assert_eq!(threads_within(1 << 30, Params { level: 1, ..params }, 8, 1 << 30), 8);
    }

    #[test]
    fn lzma2_bound_and_block_bound_do_not_overflow() {
        // Untrusted delta XzParams can carry an arbitrary 64-bit block_size; neither the
        // memory estimate nor multithreaded encoding may overflow u64.
        let max_params = Params { level: 0, extreme: false, check: checks::CRC32, block_size: u64::MAX };
        assert_eq!(lzma2_bound(u64::MAX), u64::MAX);
        assert_eq!(block_bound(u64::MAX), u64::MAX);
        let mem = encode_memory(usize::MAX, Params { block_size: 0, ..max_params }, 1024);
        assert!(mem >= 1024);
        if cfg!(target_pointer_width = "64") {
            let encoded = encode(b"a", max_params).expect("encoding with u64::MAX block_size succeeds");
            let (used, decoded) = decode(&encoded, 1024).expect("encoded xz stream decodes");
            assert_eq!(used, encoded.len());
            assert_eq!(decoded, b"a");
        } else {
            assert!(encode(b"a", max_params).is_none());
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod limit_tests {
    use super::*;

    /// One test at a time counts the blocks coded (`encode::watched`).
    static WATCH: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[3]
            })
            .collect()
    }

    /// A block the threads found past the limit is not coded again on this one (council round 5:
    /// Sol L1): each of three blocks of noise, past the limit alone, is coded once at most (the
    /// threads stop once one is past it); the stream is refused as before. Without a limit, the
    /// stream is what one thread makes. Where blocks are not coded on threads, the first block
    /// alone is coded (council round 6: Sol L7).
    #[test]
    fn a_block_past_the_limit_is_coded_once() {
        let _one = WATCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let plain = noise(3 * (256 << 10));
        let params = Params { level: 1, extreme: false, check: 1, block_size: 256 << 10 };
        encode::watched::watch(&plain);
        assert_eq!(encode_threads(&plain, params, (4, usize::MAX), 100_000), None);
        let coded = encode::watched::coded();
        assert!(if PARALLEL { (1..=3).contains(&coded) } else { coded == 1 }, "{coded} blocks coded");
        let whole = encode_threads(&plain, params, (4, usize::MAX), usize::MAX);
        assert!(whole.is_some());
        assert_eq!(whole, encode_threads(&plain, params, (1, usize::MAX), usize::MAX));
    }

    /// Blocks each within the limit, past it together: the threads stop taking blocks once those
    /// coded are past it, and the stream is refused without coding the rest (council round 6:
    /// Sol M3: all 64 were coded and held first). At limits about the stream's own size the
    /// threads' stream is the one thread's, `None` where it is `None`.
    #[test]
    fn the_threads_stop_once_the_blocks_are_past_the_limit() {
        let _one = WATCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (block, threads, limit) = (64 << 10, 4, 256 << 10);
        let plain = noise(64 * block);
        let params = Params { level: 1, extreme: false, check: 1, block_size: block as u64 };
        encode::watched::watch(&plain);
        assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), limit), None);
        let coded = encode::watched::coded();
        // A block of noise puts its text at least: past the limit after `limit / block + 1`
        // blocks, besides the one each other thread was coding then.
        let most = if PARALLEL { limit / block + threads } else { limit / block + 1 };
        assert!(coded <= most, "{coded} blocks coded, more than {most}");
        let whole = encode_threads(&plain, params, (1, usize::MAX), usize::MAX).expect("a stream without a limit");
        for limit in [whole.len() + 1, whole.len(), whole.len() - 1, whole.len() - block, whole.len() / 2] {
            assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), limit), encode_threads(&plain, params, (1, usize::MAX), limit), "limit {limit}");
        }
        assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), whole.len()).as_ref(), Some(&whole));
    }

    /// The threads count what the blocks put in the stream besides their data (council round 10:
    /// Sol M1): 4096 blocks of 64 bytes of noise with SHA-256, stored in 68 bytes, take 114 bytes
    /// each (a header of 12, the data padded to 80, the check, a record of 2), their least 62
    /// (58 before council round 11). Under a limit of 80 bytes a block (past the least of the
    /// stream, under the texts with their headers) the threads stop once those coded are past it
    /// with the least of the rest, after about 1,420 blocks; they coded all 4,096 before. At the
    /// stream's own length it is the same as on one thread, and `None` one byte under it.
    #[test]
    fn the_threads_count_the_blocks_headers_and_checks() {
        let _one = WATCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (block, count, threads) = (64, 4096, 4);
        let plain = noise(block * count);
        let params = Params { level: 0, extreme: false, check: checks::SHA256, block_size: block as u64 };
        encode::watched::watch(&plain);
        assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), 80 * count), None);
        let coded = encode::watched::coded();
        if PARALLEL {
            assert!(coded <= count / 2, "{coded} blocks coded");
        }
        let whole = encode_threads(&plain, params, (1, usize::MAX), usize::MAX).expect("a stream without a limit");
        // The blocks of 112 bytes, the index (its records of 2 bytes, padded) and the footer.
        assert_eq!(whole.len(), 12 + 112 * count + (1 + 2 + 2 * count).next_multiple_of(4) + 4 + 12);
        assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), whole.len()).as_ref(), Some(&whole));
        assert_eq!(encode_threads(&plain, params, (threads, usize::MAX), whole.len() - 1), None);
    }

    /// The streams the refusal of blocks past the limit with their check (council round 9: Sol
    /// M1) keeps: every check, on one thread and on several, blocks of one byte (a block takes 22
    /// bytes and its check, a few bytes more for the whole stream) and others, the same under a
    /// limit of their own length, `None` under one byte less and under what the blocks take; a
    /// check this crate does not compute, `None` at every limit.
    #[test]
    fn streams_within_the_limit_with_their_check_are_kept() {
        let plain = noise(3000);
        for check in 0..=16 {
            for (len, block_size) in [(1, 1), (2, 1), (100, 1), (3000, 1), (3000, 7), (3000, 1000), (3000, 0), (0, 1)] {
                for threads in [1, 2, 4] {
                    let params = Params { level: 0, extreme: false, check, block_size };
                    let encoded = |limit| encode_threads(&plain[..len], params, (threads, usize::MAX), limit);
                    let Some(whole) = encoded(usize::MAX) else {
                        assert!(check_of(check, b"").is_none(), "check {check}");
                        for limit in [0, 1 << 20, isize::MAX.unsigned_abs(), usize::MAX - 1] {
                            assert_eq!(encoded(limit), None, "check {check}, limit {limit}");
                        }
                        continue;
                    };
                    let label = alloc::format!("check {check}, {len} B in blocks of {block_size}, threads {threads}");
                    assert_eq!(Some(&whole), encode_threads(&plain[..len], params, (1, usize::MAX), usize::MAX).as_ref(), "{label}");
                    assert_eq!(encoded(whole.len()).as_ref(), Some(&whole), "{label}");
                    assert_eq!(encoded(whole.len() - 1), None, "{label}");
                    let blocks = if block_size == 0 { 1 } else { len.div_ceil(block_size as usize) };
                    let floor = blocks * (22 + check_size(check));
                    assert!(whole.len() > floor, "{label}: {} bytes", whole.len());
                    if block_size == 1 {
                        // As little as a stream of such blocks takes.
                        assert!(whole.len() - floor <= 40 + varint_len(blocks as u64), "{label}: {} bytes", whole.len());
                    }
                    assert_eq!(encoded(floor), None, "{label}");
                }
            }
        }
    }
}

#[cfg(test)]
mod least_tests {
    use super::*;

    /// Each block of the xz `stream` (a check of `check_len` bytes) in order: its text's length,
    /// and the bytes it takes of the stream (the block and its index record), read from the index;
    /// together the blocks are all between the stream's header and its index.
    fn blocks_taken(stream: &[u8], check_len: usize) -> Vec<(usize, usize)> {
        let n = stream.len();
        let index_start = n - 12 - (u32_at(stream, n - 8).expect("a footer") as usize + 1) * 4;
        let mut at = index_start + 1;
        let count = read_varint(stream, &mut at).expect("the blocks' count");
        let mut padded = 0;
        let blocks = (0..count)
            .map(|_| {
                let start = at;
                let unpadded = read_varint(stream, &mut at).expect("a block's unpadded size") as usize;
                let len = read_varint(stream, &mut at).expect("a block's length") as usize;
                let block = (unpadded - check_len).next_multiple_of(4) + check_len;
                padded += block;
                (len, block + (at - start))
            })
            .collect();
        assert_eq!(padded, index_start - 12);
        blocks
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_4f6c_dd1d_u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[5]
            })
            .collect()
    }

    /// The least a block takes of a stream (council round 10: Sol M1; council round 11: Neon M1,
    /// Sol M1) against real streams: every block length from 1 to 4 KiB and lengths about the
    /// stored chunks' 64 KiB, the coded chunks' 2 MiB and the dictionaries of presets 0 and 1;
    /// text that codes to as little as it can (zeros: presets 0 and 9e, the fast and the best
    /// parser) and to more than itself (noise, stored: preset 0); presets 0 and 6 for the long
    /// lengths; every check this crate computes (the others refuse every stream); one block (a
    /// header without sizes) and blocks of the length with a shorter last one. Each block takes
    /// its least at least, exactly that if it holds 5 bytes or fewer in a stream of such blocks or
    /// 9 to 127 zeros (data of 13 to 16 bytes); [`stream_least`] is the sum and the stream's own
    /// bytes, which it takes and at most the index's padding of 3 more.
    #[test]
    fn blocks_take_their_least_at_least() {
        let (zeros, noise) = (vec![0u8; (1 << 21) + 2], noise((1 << 21) + 2));
        let spots = [65_535, 65_536, 65_537, 131_072, 262_143, 262_144, 262_145, 1 << 20, (1 << 21) - 1, 1 << 21, (1 << 21) + 1];
        let (mut blocks, mut exact) = (0usize, 0usize);
        for len in (1..=4096).chain(spots) {
            let presets: [&[(u8, bool)]; 2] = if len <= 4096 { [&[(0, false), (9, true)], &[(0, false)]] } else { [&[(0, false), (6, false)]; 2] };
            for ((text, presets), zero) in [&zeros, &noise].into_iter().zip(presets).zip([true, false]) {
                for &(level, extreme) in presets {
                    for check in 0..=15 {
                        for (block_size, plain) in [(0, &text[..len]), (len as u64, &text[..if len <= 1024 { 2 * len + 1 } else { len + 1 }])] {
                            let params = Params { level, extreme, check, block_size };
                            let Some(stream) = encode(plain, params) else {
                                assert!(check_of(check, b"").is_none(), "check {check}");
                                continue;
                            };
                            let label = alloc::format!("{len} B blocks of {block_size}, preset {level}{extreme:?}, check {check}");
                            let taken = blocks_taken(&stream, check_size(check));
                            let (size, sized) = if block_size == 0 { (plain.len(), false) } else { (len, true) };
                            let own = 12 + 1 + varint_len(taken.len() as u64) + 4 + 12;
                            assert_eq!(stream_least(plain.len(), size, check, sized), taken.iter().map(|&(l, _)| block_least(l, check, sized)).sum::<usize>() + own, "{label}");
                            let padding = stream.len().checked_sub(taken.iter().map(|&(_, t)| t).sum::<usize>() + own).expect("the stream takes its own bytes");
                            assert!(padding <= 3, "{label}: the stream's own bytes and {padding} more");
                            for &(l, t) in &taken {
                                let least = block_least(l, check, sized);
                                assert!(least <= t, "{label}: a block of {l} takes {t}, less than {least}");
                                if (l <= 5 && size <= 5) || (zero && (9..=127).contains(&l)) {
                                    assert_eq!(least, t, "{label}: a block of {l}");
                                    exact += 1;
                                }
                                blocks += 1;
                            }
                        }
                    }
                }
            }
        }
        std::eprintln!("{blocks} blocks, {exact} of them exactly their least");
    }
}

/// Growing past 1 GiB on 32-bit targets (C16).
#[cfg(test)]
mod growth_tests {
    use super::*;
    use std::vec;

    /// A `Vec` of `len` bytes holding `cap`.
    fn holding(len: usize, cap: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(cap);
        v.resize(len, 7);
        assert_eq!(v.capacity(), cap);
        v
    }

    /// [`put`] grows `out` as the write itself does (`Vec`'s doubling), and a push as a write of
    /// one byte; [`make_room_by_doubling`] as writes of a few bytes, one after another.
    #[test]
    fn growth_is_the_writes_own() {
        let bytes = [3u8; 300];
        for cap in [0usize, 1, 7, 8, 9, 63, 64, 65, 100, 257] {
            for len in [0, 1.min(cap), cap / 2, cap.saturating_sub(3), cap.saturating_sub(1), cap] {
                for n in [0, 1, 2, 3, 4, 6, 7, 10, 64, 129, 300] {
                    let (mut ours, mut theirs) = (holding(len, cap), holding(len, cap));
                    put(&mut ours, &bytes[..n]).expect("room");
                    theirs.extend_from_slice(&bytes[..n]);
                    assert_eq!((ours.len(), ours.capacity()), (theirs.len(), theirs.capacity()), "{cap} {len} {n}");
                    let (mut ours, mut theirs) = (holding(len, cap), holding(len, cap));
                    make_room_by_doubling(&mut ours, n).expect("room");
                    let room = ours.capacity();
                    ours.extend_from_slice(&bytes[..n]);
                    for chunk in bytes[..n].chunks(6) {
                        theirs.extend_from_slice(chunk);
                    }
                    assert_eq!((room, ours.len()), (theirs.capacity(), theirs.len()), "{cap} {len} {n}");
                }
                let (mut ours, mut theirs) = (holding(len, cap), holding(len, cap));
                put(&mut ours, &[1]).expect("room");
                theirs.push(1);
                assert_eq!(ours.capacity(), theirs.capacity(), "{cap} {len}");
            }
        }
    }

    /// Past what a `Vec` holds, `None`: no "capacity overflow" panic, nothing allocated.
    #[test]
    fn room_past_what_a_vec_holds_is_none() {
        let mut v = vec![0u8; 16];
        assert_eq!(make_room(&mut v, isize::MAX.unsigned_abs() - 15), None);
        assert_eq!(make_room(&mut v, usize::MAX), None);
        assert_eq!((v.len(), v.capacity()), (16, 16));
    }

    /// On a 32-bit target, doubling 1 GiB asks for more than a `Vec` holds: the room is then
    /// made for the bytes alone (address space only: nothing is written).
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn past_1_gib_room_is_made_for_the_bytes_alone() {
        let mut v: Vec<u8> = Vec::with_capacity(1 << 30);
        assert_eq!(make_room(&mut v, (1 << 30) + 5), Some(()));
        assert_eq!(v.capacity(), (1 << 30) + 5);
        let mut v: Vec<u8> = Vec::with_capacity(1 << 30);
        assert_eq!(make_room_by_doubling(&mut v, (1 << 30) + 5), Some(()));
        assert_eq!(v.capacity(), (1 << 30) + 5);
    }

    /// A block's LZMA2 data past 1 GiB (incompressible) is kept on one thread with no limit: it
    /// grew by doubling, which past 1 GiB asks for almost 2 GB (aborting where the address space
    /// has no room for it) or more than a `Vec` holds ("capacity overflow").
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "about 2.2 GB and a minute or more on i686: run explicitly"]
    fn lzma2_data_past_1_gib_is_kept() {
        let len = (1 << 30) + (1 << 20);
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        let plain: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[3]
            })
            .collect();
        let data = encode::lzma2(&plain, encode::Options::preset(0, false), usize::MAX, false, &mut None).expect("kept");
        assert!(data.len() > len);
        assert_eq!(data.last(), Some(&0));
    }

    /// `decode_into` reports allocation failure (bit 1) separately from logical `limit` (bit 0),
    /// and `decode_within` folds both into `over` (council r20, Opus E1).
    #[test]
    fn decode_into_distinguishes_oom_from_logical_limit() {
        let plain = b"xz allocation vs limit check".repeat(40);
        let xz = encode(&plain, Params { level: 0, extreme: false, check: 1, block_size: 0 }).expect("encode ok");
        let (mut hit, mut out, mut read) = (0u8, Vec::new(), 0);
        assert!(decode_into(&xz, 16, &mut hit, &mut out, &mut read).is_none());
        assert_eq!(hit, 1, "logical limit: hit={hit}");
        faults::fail(0);
        let (mut hit, mut out, mut read) = (0u8, Vec::new(), 0);
        assert!(decode_into(&xz, plain.len() * 2, &mut hit, &mut out, &mut read).is_none());
        assert_eq!(hit, 2, "allocation failure: hit={hit}");
        faults::fail(0);
        let mut combined = false;
        assert!(decode_within(&xz, plain.len() * 2, &mut combined).is_none());
        assert!(combined, "decode_within must fold oom into over");
    }

    /// Rejected complete xz block headers and failed block checks still advance `read` (council r20, Astra E2).
    #[test]
    fn decode_into_counts_rejected_block_header_and_check() {
        let mut bad_header = vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0, 0];
        bad_header.extend_from_slice(&check::crc32(0, &[0, 0]).to_le_bytes());
        bad_header.push(0xff); // 1024-byte block header
        bad_header.resize(12 + 1024, 0xaa);
        let (mut hit, mut out, mut read) = (0u8, Vec::new(), 0);
        assert!(decode_into(&bad_header, 1 << 20, &mut hit, &mut out, &mut read).is_none());
        assert_eq!(read, 12 + 1024);

        // Corrupt the CRC32 block check of a valid xz stream: `read` must pass the check bytes.
        let mut bad_check = encode(b"hello xz check", Params { level: 0, extreme: false, check: 1, block_size: 0 }).expect("encode ok");
        let (mut hit, mut out, mut read) = (0u8, Vec::new(), 0);
        let full = decode_into(&bad_check, 1 << 20, &mut hit, &mut out, &mut read).expect("valid xz");
        assert_eq!(full, bad_check.len());
        let check_end = read;
        bad_check[check_end - 1] ^= 0xff;
        let (mut hit, mut out, mut read) = (0u8, Vec::new(), 0);
        assert!(decode_into(&bad_check, 1 << 20, &mut hit, &mut out, &mut read).is_none());
        assert_eq!(read, check_end);
    }
}
