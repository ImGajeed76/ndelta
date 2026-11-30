//! Compressed containers: gzip members and zip entries are deltas of their contents.
//!
//! A small change inside a deflate stream changes its compressed bytes from there on, so the
//! raw bytes of two versions of a `.tar.gz`, `.jar` or `.apk` have little in common. Both
//! sides inflate every deflate stream they find in the base and append the plain texts to it.
//! The new data's streams that the base does not hold verbatim are replaced by their plain
//! text, plus what it takes to deflate them again to exactly the same bytes: for streams that
//! zlib's deflate writes with some setting (most of them: libpng, `LibreOffice`, Java's jar
//! tool, Android's zip tools), two bytes naming the setting (`ndelta_deflate::zlib`); for the
//! others, corrections to a zlib-like prediction of their tokens (`ndelta_deflate::correct`,
//! after Dirk Steinke's preflate). The expanded new data is then an ordinary delta against the
//! expanded base. Streams the base holds verbatim stay as they are.
//!
//! PNG images: the zlib stream that their IDAT chunks hold between them is one stream; its
//! corrections also record the chunk sizes and the zlib header, from which the decoder frames
//! the rebuilt stream again (lengths, CRCs and the Adler-32 checksum computed).
//!
//! DEX files among the streams (the code of an `.apk`): each expanded new one is paired with a
//! base one, whose plain text in the expanded base is rewritten into the new one's numbering
//! ([`crate::dex`]); the maps go in front, in the filter layer (filter 5).

use crate::prelude::*;

use alloc::collections::BTreeMap;

use crate::{Error, Options, read_varint, write_varint};
use ndelta_deflate::zlib::Recipe;
#[cfg(feature = "corrections")]
use ndelta_deflate::correct;
#[cfg(not(feature = "corrections"))]
use crate::correct_stub as correct;

/// First byte of a container delta, its scan named by a varint of flags after it (version 3):
/// [`Scan::XZ`], [`Scan::PDF`], [`Scan::PNG`]. Versions 1 (`0x10`, flags 0) and 2 (`0x30`, xz
/// only) are retired: decoders refuse them as an unsupported version, and the bytes stay unused.
pub(crate) const CONTAINER_SCAN_BYTE: u8 = 0x40;

/// Whether `delta` starts with a container layer.
pub(crate) fn is_layer(delta: &[u8]) -> bool {
    delta.first() == Some(&CONTAINER_SCAN_BYTE)
}

/// What the scan for streams includes besides gzip members and zip entries.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Scan {
    xz: bool,
    pdf: bool,
    png: bool,
    /// Whether the manifest may name streams zlib's settings rebuild ([`Kind::Zlib`]).
    zlib: bool,
    /// Whether it may name streams rebuilt from `ndelta_deflate::correct` corrections
    /// ([`Kind::Corrected`]).
    correct: bool,
    /// Whether it may name streams whose corrections also guess from a base stream
    /// ([`Kind::Followed`]).
    follow: bool,
    /// Whether zstd frames are expanded ([`Kind::Zstd`]).
    zstd: bool,
    /// Whether streams of up to `MAX_STREAM_PLAIN_BIG` plain bytes are expanded (a stream's
    /// changed archive entry, where one stream may be a 1.7 GB tar).
    big: bool,
    /// Whether the header lists ranges of the base the scan passes over: base streams the new
    /// data holds byte for byte, left compressed ([`skipped`]).
    skips: bool,
}

impl Scan {
    const XZ: u64 = 1;
    const PDF: u64 = 2;
    const PNG: u64 = 4;
    const ZLIB: u64 = 8;
    const CORRECT: u64 = 16;
    const FOLLOW: u64 = 32;
    const ZSTD: u64 = 64;
    const BIG: u64 = 128;
    const SKIPS: u64 = 256;

    fn flags(self) -> u64 {
        (u64::from(self.xz) * Self::XZ)
            | (u64::from(self.pdf) * Self::PDF)
            | (u64::from(self.png) * Self::PNG)
            | (u64::from(self.zlib) * Self::ZLIB)
            | (u64::from(self.correct) * Self::CORRECT)
            | (u64::from(self.follow) * Self::FOLLOW)
            | (u64::from(self.zstd) * Self::ZSTD)
            | (u64::from(self.big) * Self::BIG)
            | (u64::from(self.skips) * Self::SKIPS)
    }

    fn from_flags(flags: u64) -> Result<Self, Error> {
        if flags & !(Self::XZ | Self::PDF | Self::PNG | Self::ZLIB | Self::CORRECT | Self::FOLLOW | Self::ZSTD | Self::BIG | Self::SKIPS) != 0 {
            return Err(Error::UnsupportedVersion);
        }
        for bit in 0..9 {
            if flags >> bit & 1 == 1 {
                trace!("scan flag", 1 << bit);
            }
        }
        Ok(Self {
            xz: flags & Self::XZ != 0,
            pdf: flags & Self::PDF != 0,
            png: flags & Self::PNG != 0,
            zlib: flags & Self::ZLIB != 0,
            correct: flags & Self::CORRECT != 0,
            follow: flags & Self::FOLLOW != 0,
            zstd: flags & Self::ZSTD != 0,
            big: flags & Self::BIG != 0,
            skips: flags & Self::SKIPS != 0,
        })
    }
}

/// Where the raw deflate data of a PDF stream at `i` starts: the keyword `stream`, an end of
/// line, and a zlib header without a preset dictionary.
fn pdf_zlib_start(data: &[u8], i: usize) -> Option<usize> {
    let rest = data.get(i..)?;
    let mut p = 6;
    if !rest.starts_with(b"stream") {
        return None;
    }
    if rest.get(p) == Some(&b'\r') {
        p += 1;
    }
    if rest.get(p) != Some(&b'\n') {
        return None;
    }
    let (cmf, flg) = (*rest.get(p + 1)?, *rest.get(p + 2)?);
    zlib_header(cmf, flg).then_some(i + p + 3)
}

/// Whether `cmf` and `flg` are a zlib header of deflate data without a preset dictionary.
fn zlib_header(cmf: u8, flg: u8) -> bool {
    let header = u16::from(cmf) << 8 | u16::from(flg);
    cmf & 0x0f == 8 && cmf >> 4 <= 7 && header % 31 == 0 && flg & 0x20 == 0
}

#[cfg(any(all(test, feature = "std"), feature = "research"))]
static IDAT_STEPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The data whose PNG chunk reads [`IDAT_STEPS`] counts, by address (0: any data), so that a
/// test counts its own scan's steps while other tests scan theirs.
#[cfg(any(all(test, feature = "std"), feature = "research"))]
static IDAT_WATCH: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(any(all(test, feature = "std"), feature = "research"))]
fn count_idat_step(data: &[u8]) {
    let watch = IDAT_WATCH.load(core::sync::atomic::Ordering::Relaxed);
    if watch == 0 || watch == data.as_ptr() as usize {
        IDAT_STEPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Resets the PNG chunk read counter (a step-count oracle for fuzzing: each read of an `IDAT`
/// chunk's length while scanning a base counts one).
#[cfg(feature = "research")]
pub fn reset_idat_steps() {
    IDAT_STEPS.store(0, core::sync::atomic::Ordering::Relaxed);
}

/// The PNG chunk reads counted since [`reset_idat_steps`].
#[cfg(feature = "research")]
pub fn take_idat_steps() -> usize {
    IDAT_STEPS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

fn u32_be(data: &[u8], i: usize) -> Option<usize> {
    #[cfg(any(all(test, feature = "std"), feature = "research"))]
    count_idat_step(data);
    usize::try_from(u32::from_be_bytes(*data.get(i..)?.first_chunk()?)).ok()
}

/// The IDAT chunks of a PNG from the one whose type is at `i` on: where they end, the sizes of
/// their data and the data joined (a zlib stream).
#[inline(never)]
fn idat_chunks(data: &[u8], i: usize) -> Option<(usize, Vec<usize>, Vec<u8>)> {
    let mut at = i.checked_sub(4)?;
    if u32_be(data, at)? < 2 || !data.get(i + 4..i + 6).is_some_and(|h| zlib_header(h[0], h[1])) {
        return None;
    }
    let mut spans = Vec::new();
    while data.get(at + 4..at + 8) == Some(b"IDAT") {
        let len = u32_be(data, at)?;
        let end = (at + 8).checked_add(len)?;
        data.get(at + 8..end)?;
        spans.push((at + 8, len));
        at = end.checked_add(4).filter(|&e| e <= data.len())?;
    }
    let mut joined = Vec::with_capacity(spans.iter().map(|s| s.1).sum());
    for &(from, len) in &spans {
        joined.extend_from_slice(&data[from..from + len]);
    }
    Some((at, spans.into_iter().map(|s| s.1).collect(), joined))
}

/// No chunk: the end of a chain, or (as a total) a chain that a cut-off chunk ends.
const NO_CHUNK: usize = usize::MAX;

/// A complete IDAT chunk of the data a scan reads (its CRC within the data).
#[derive(Clone, Copy)]
struct Chunk {
    /// Where its type is.
    at: usize,
    /// Its data's bytes.
    len: usize,
    /// The data bytes of the chain from it: it and the IDAT chunks after it ([`NO_CHUNK`]: one
    /// of those is cut off, so no PNG stream starts here).
    total: usize,
    /// Where the chain ends (after the last chunk's CRC).
    end: usize,
    /// The next chunk of the chain holding data (index; [`NO_CHUNK`]: none).
    next: usize,
}

/// The IDAT chunks of the data a scan reads, found in one pass with what each chain from them
/// holds, so that the PNG stream at each candidate costs no walk of its chunks: chains of many
/// chunks, each a candidate, took the scan quadratic time and memory (a few KiB of chunks of
/// two bytes, gigabytes in all).
struct Idat {
    /// In order of `at`.
    chunks: Vec<Chunk>,
}

impl Idat {
    #[inline(never)]
    fn new(data: &[u8]) -> Self {
        let mut chunks = Vec::new();
        let mut from = 4;
        // The text `IDAT` does not overlap itself: each found is one past the last.
        while let Some(found) = data.get(from..).and_then(|rest| ndelta_memmem::find(rest, b"IDAT")) {
            let at = from + found;
            from = at + 4;
            if let Some(len) = u32_be(data, at - 4)
                && let Some(end) = (at + 8).checked_add(len).filter(|&end| end <= data.len())
            {
                chunks.push(Chunk { at, len, total: len, end, next: NO_CHUNK });
            }
        }
        // From the last: the chunk after each, later in the data, is done.
        for k in (0..chunks.len()).rev() {
            let after = chunks[k].end + 4;
            if data.get(after..after + 4) != Some(b"IDAT") {
                continue;
            }
            let Some(j) = find(&chunks, after) else {
                chunks[k].total = NO_CHUNK;
                continue;
            };
            let next = chunks[j];
            chunks[k].total = chunks[k].len.checked_add(next.total).unwrap_or(NO_CHUNK);
            chunks[k].end = next.end;
            chunks[k].next = if next.len > 0 { j } else { next.next };
        }
        Self { chunks }
    }

    /// The chunk whose type is at `i`.
    fn find(&self, i: usize) -> Option<usize> {
        find(&self.chunks, i)
    }
}

/// The chunks [`Idat::new`] finds in `data`, counted.
fn idat_count(data: &[u8]) -> usize {
    let (mut count, mut from) = (0, 4);
    while let Some(found) = data.get(from..).and_then(|rest| ndelta_memmem::find(rest, b"IDAT")) {
        let at = from + found;
        from = at + 4;
        let len = data[at - 4..].first_chunk().and_then(|b| usize::try_from(u32::from_be_bytes(*b)).ok());
        count += usize::from(len.and_then(|len| (at + 8).checked_add(len)).is_some_and(|end| end <= data.len()));
    }
    count
}

/// The chunk of `chunks` whose type is at `i`.
#[inline(never)]
fn find(chunks: &[Chunk], i: usize) -> Option<usize> {
    chunks.binary_search_by_key(&i, |c| c.at).ok()
}

/// The data of the chain from a chunk joined (a zlib stream), kept for the chunks after it: a
/// scan meets the candidates of a chain in order and takes each from here.
struct Joined {
    /// The chunk of the chain met last ([`NO_CHUNK`]: none yet).
    at: usize,
    bytes: Vec<u8>,
}

impl Joined {
    const NEW: Self = Self { at: NO_CHUNK, bytes: Vec::new() };

    /// The data of the chain from chunk `k` joined (`k` never less than before).
    #[inline(never)]
    fn of(&mut self, data: &[u8], chunks: &[Chunk], k: usize) -> &[u8] {
        let mut kept = self.at;
        while kept < k {
            kept = chunks[kept].next;
        }
        if kept != k {
            if kept == NO_CHUNK {
                self.bytes = Vec::new();
            }
            let mut bytes = Vec::with_capacity(chunks[k].total);
            let mut m = k;
            while m != NO_CHUNK {
                #[cfg(any(all(test, feature = "std"), feature = "research"))]
                count_idat_step(data);
                while kept < m {
                    kept = chunks[kept].next;
                }
                // A chain going on with the one kept: its bytes from there.
                if kept == m {
                    bytes.extend_from_slice(&self.bytes[self.bytes.len() - chunks[m].total..]);
                    break;
                }
                let c = &chunks[m];
                bytes.extend_from_slice(&data[c.at + 4..][..c.len]);
                m = c.next;
            }
            self.bytes = bytes;
        }
        self.at = k;
        &self.bytes[self.bytes.len() - chunks[k].total..]
    }
}

/// The PNG stream whose first IDAT chunk's type is at `i`, if one of at most `limit` bytes of
/// plain text is there, and where the scan goes on after it; `joined` keeps the chain joined
/// for the scan's next candidates (none: a scan ahead on threads).
fn png_stream_at(data: &[u8], i: usize, limit: usize, idat: &Idat, joined: Option<&mut Joined>, over: &mut bool) -> Option<(Stream, usize)> {
    let k = idat.find(i)?;
    let c = idat.chunks[k];
    if c.len < 2 || !zlib_header(data[i + 4], data[i + 5]) || c.total == NO_CHUNK || c.total < 6 + MIN_STREAM {
        return None;
    }
    let mut own = Joined::NEW;
    let zlib = if c.next == NO_CHUNK { &data[i + 4..][..c.len] } else { joined.unwrap_or(&mut own).of(data, &idat.chunks, k) };
    let (len, plain) = inflate(&zlib[2..], limit, None, over)?;
    let stream = Stream { start: i - 4, len: c.end - (i - 4), plain, kind: Kind::Png, name: None, pdf: false, scanned: i..c.end };
    (len + 6 == zlib.len()).then_some((stream, c.end))
}

/// The CRC-32 of PNG chunks (ISO 3309), a byte at a time.
fn crc32(parts: &[&[u8]]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut n = 0u32;
        while n < 256 {
            let mut c = n;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            table[n as usize] = c;
            n += 1;
        }
        table
    };
    let mut c = u32::MAX;
    for &b in parts.iter().copied().flatten() {
        c = TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// The Adler-32 checksum of a zlib stream's plain text.
fn adler32(data: &[u8]) -> u32 {
    // At most 5552 bytes keep the sums below 2^32 between reductions.
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// Percent of level 1's inner delta that level 2's is assumed to reach at least (see
/// [`encode`]): 288 container pairs at level 2 had 0.178-1.0 of it (median 0.957); 15 kept
/// every pair the container won and skipped 74% of the expanded data's coding.
const INNER_FLOOR_PERCENT: usize = 15;

/// The container layer's own decoding work beyond its inner delta's, in thousandths of a
/// nanosecond (as [`crate::segment_work`], cycles at 4.5 a nanosecond), for level 3's price
/// ([`crate::container_price`]) and its inner delta's cap: a decode, a stream rebuilt, a byte
/// that rebuilds it (settings, corrections, exceptions), a packed byte of the base's streams
/// inflated and a byte of new data. Fitted with the rebuild costs below to one-thread decoding
/// cycles of 701 container deltas of the tuning sets (office documents, PDFs, PNG images,
/// notebooks, jars, APKs, archives at levels 2 and 3) together with the other binary kinds, each
/// kind weighted alike, out of fold by file (LOG 2026-11-07 "deflate chain steps", "steps by
/// level"): mean |log| error over container deltas 0.296 -> 0.209 with the steps, 0.161 with
/// their costs by zlib's level and by settings or following; archives' predicted/measured 0.43
/// -> 0.73 -> 0.99, APKs' 0.37 -> 0.61 -> 0.94, a 16 MB PNG symbol sheet's 1.27 -> 1.01.
const DECODE_WORK: u64 = 60_720_705;
const PIECE_WORK: u64 = 31_069_531;
const FIX_WORK: u64 = 2_655_613;
const PACKED_WORK: u64 = 7_563;
const OUT_WORK: u64 = 357;
/// A stream deflated again by zlib's settings ([`Kind::Zlib`], [`Kind::ZlibPng`]) or following
/// a base stream's tokens ([`Kind::ZlibFollowed`]), where the match candidates deflating tries
/// are counted (hash chain steps, as the encoder counts them checking the rebuild:
/// [`ndelta_deflate::zlib::find_recipe_counted`], `follow_tokens`): a stream at zlib's levels
/// 1-6 and 7-9, a plain byte (zlib's more for each of its first [`WARM_BYTES`]: its window and
/// tables filling) and a step at those levels. Fitted to library decodes (in process, one
/// thread, fresh buffers) of 894 container deltas of the tuning sets (jars, APKs, office
/// documents, PDFs, tar.gz files and zips of tars, images), each stream rebuilt both ways
/// (lib round 25: 15,584 streams), on each decode's summed rebuild time, each family weighted
/// alike; out of fold by family the summed time's error was within main's on APKs and below it
/// on jars (0.17 against 0.24 mean |log|), office (0.20, 0.27) and PDFs (0.37, 0.40).
/// Following costs more a byte (taking the base's tokens, its parse's records) and a step (its
/// parse starts afresh after them): it is taken only where faster ([`deflate_rebuild`]).
const ZLIB_PIECE_WORK: [u64; 2] = [29_813_098, 105_772_378];
const ZLIB_BYTE_WORK: u64 = 1_550;
const ZLIB_WARM_WORK: u64 = 2_836;
const WARM_BYTES: usize = 1 << 15;
const FOLLOW_PIECE_WORK: [u64; 2] = [69_393_206, 309_383_922];
const FOLLOW_BYTE_WORK: u64 = 3_849;
const STEP_WORK: [[u64; 2]; 2] = [[2_319, 967], [4_821, 1_355]];
/// From corrections, per plain byte.
const CORRECTED_WORK: u64 = 1_553;
/// Per plain byte deflated again where the steps are not counted (streams too large to check
/// in memory, [`direct_recipe`], and before a stream is analysed), as fitted without them to
/// the same library decodes (lib round 25; was 3,270 and 11,490 from CLI decodes); xz frames,
/// not measured, as zlib's slow levels.
const ZLIB_WORK: [u64; 2] = [2_642, 15_239];
/// Per plain byte of a zstd frame compressed again, at the tool's default levels (up to
/// `ZSTD_FAST_LEVELS`) and its high ones: 2.8 ns (median of 31 frames of zstd -3 from a pipe of
/// 1-16 MB text tuning files, user and kernel time of one-thread level 2 decodes, the rest
/// modelled; was taken as zlib's slow levels, 11.5, which modelled those containers' decodes
/// at 2.6x their time) and 172 ns (15 package frames of levels 19 and 20 rebuilt in library
/// decodes at level 6, lib round 25; was 472 from the zstd tool's own time).
const ZSTD_WORK: [u64; 2] = [2_800, 171_621];
const ZSTD_FAST_LEVELS: u8 = 4;
const FOLLOW_WORK: [u64; 2] = [2_600, 5_070];

/// How a stream's deflate is rebuilt, for its modelled time: zlib's level and the match
/// candidates deflating tries, where counted.
type Deflating = (u8, Option<u64>);

/// The decoder's work (thousandths of a nanosecond, [`DECODE_WORK`]) rebuilding a stream of
/// kind `kind` deflated as `deflating` says from `plain` bytes and `these` bytes.
fn rebuild_time(kind: Kind, (level, steps): Deflating, plain: usize, these: usize) -> u64 {
    let slow = usize::from(level > 6);
    let deflating = match (kind, steps) {
        (Kind::Zlib | Kind::ZlibPng, Some(steps)) => {
            return ZLIB_PIECE_WORK[slow] + ZLIB_BYTE_WORK * plain as u64 + ZLIB_WARM_WORK * plain.min(WARM_BYTES) as u64 + STEP_WORK[0][slow].saturating_mul(steps);
        }
        (Kind::ZlibFollowed, Some(steps)) => return FOLLOW_PIECE_WORK[slow] + FOLLOW_BYTE_WORK * plain as u64 + STEP_WORK[1][slow].saturating_mul(steps),
        (Kind::Zlib | Kind::ZlibPng, None) => ZLIB_WORK[slow] * plain as u64,
        (Kind::ZlibFollowed, None) => FOLLOW_WORK[slow] * plain as u64,
        _ if kind.corrected() => CORRECTED_WORK * plain as u64,
        (Kind::Zstd, _) => ZSTD_WORK[usize::from(level > ZSTD_FAST_LEVELS)] * plain as u64,
        _ => ZLIB_WORK[1] * plain as u64,
    };
    PIECE_WORK + FIX_WORK * these as u64 + deflating
}

/// About what rebuilding stream `s` (compressed as `raw`) takes before it is analysed: deflating
/// it again at zlib's per-byte cost for the level its header names ([`ZLIB_WORK`]; a PNG's zlib
/// header, else the default levels' cost).
fn likely_rebuild_time(s: &Stream, raw: &[u8]) -> u64 {
    let header = if s.kind.png() { idat_chunks(raw, 4).and_then(|(_, _, zlib)| zlib.get(1).copied()) } else { None };
    // FLEVEL 3: zlib's levels 7-9.
    let slow = usize::from(header.is_some_and(|flg| flg >> 6 == 3));
    PIECE_WORK + ZLIB_WORK[slow] * s.plain.len() as u64
}

/// IDAT chunk sizes: all but the last the same (as PNG writers make them), or each listed.
#[derive(Debug, PartialEq, Eq)]
enum IdatSizes {
    Uniform { count: usize, size: usize, last: usize },
    Listed(Vec<usize>),
}

impl IdatSizes {
    fn count(&self) -> usize {
        match self {
            Self::Uniform { count, .. } => *count,
            Self::Listed(sizes) => sizes.len(),
        }
    }

    /// The sizes' sum, if it fits (without going through a uniform list's sizes).
    fn total(&self) -> Option<usize> {
        match self {
            Self::Uniform { count, size, last } => (count - 1).checked_mul(*size)?.checked_add(*last),
            Self::Listed(sizes) => sizes.iter().try_fold(0usize, |sum, &n| sum.checked_add(n)),
        }
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        let (listed, uniform): (&[usize], _) = match self {
            Self::Uniform { count, size, last } => (&[], Some((*count, *size, *last))),
            Self::Listed(sizes) => (sizes, None),
        };
        let uniform = uniform.into_iter().flat_map(|(count, size, last)| core::iter::repeat_n(size, count - 1).chain([last]));
        listed.iter().copied().chain(uniform)
    }
}

/// The IDAT chunks of `sizes` that frame `zlib`, the joined zlib stream, if the sizes add up
/// to its length.
fn idat_frame(zlib: &[u8], sizes: &IdatSizes) -> Option<Vec<u8>> {
    if sizes.total()? != zlib.len() {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(zlib.len().checked_add(sizes.count().checked_mul(12)?)?).ok()?;
    let mut at = 0;
    for len in sizes.iter() {
        let chunk = &zlib[at..at + len];
        at += len;
        out.extend_from_slice(&u32::try_from(len).ok()?.to_be_bytes());
        out.extend_from_slice(b"IDAT");
        out.extend_from_slice(chunk);
        out.extend_from_slice(&crc32(&[b"IDAT", chunk]).to_be_bytes());
    }
    Some(out)
}

/// Writes the IDAT chunk sizes of a PNG stream: their count and whether all but the last have
/// the same size (as PNG writers make them), then that size or each but the last.
fn write_idat_sizes(out: &mut Vec<u8>, sizes: &[usize]) {
    let (last, rest) = sizes.split_last().unwrap_or((&0, &[]));
    let uniform = rest.windows(2).all(|w| w[0] == w[1]);
    write_varint(out, ((sizes.len() as u64) << 1) | u64::from(uniform));
    match rest.first() {
        Some(&first) if uniform => write_varint(out, first as u64),
        _ => rest.iter().for_each(|&n| write_varint(out, n as u64)),
    }
    write_varint(out, *last as u64);
}

/// Reads the sizes [`write_idat_sizes`] wrote, of at most `max_count` chunks. Nothing is
/// allocated for a count the data cannot hold: a uniform list stays a count, a listed one
/// takes a byte of `data` a size at least.
fn read_idat_sizes(data: &[u8], pos: &mut usize, max_count: usize) -> Result<IdatSizes, Error> {
    let head = read_varint_at(data, pos)?;
    let count = usize::try_from(head >> 1).map_err(|_| Error::Corrupt)?;
    if count == 0 || count > max_count {
        return Err(Error::Corrupt);
    }
    if head & 1 == 1 && count > 1 {
        let size = read_usize(data, pos)?;
        return Ok(IdatSizes::Uniform { count, size, last: read_usize(data, pos)? });
    }
    if count > data.len().saturating_sub(*pos) {
        return Err(Error::Truncated);
    }
    let sizes = (0..count).map(|_| read_usize(data, pos)).collect::<Result<_, _>>()?;
    Ok(IdatSizes::Listed(sizes))
}
/// Deflate streams shorter than this stay as they are.
const MIN_STREAM: usize = 32;
/// Inflating stops at this much plain text per stream, and at `MAX_PLAIN` over all of them,
/// so that a hostile base cannot make the decoder inflate without end.
const MAX_STREAM_PLAIN: usize = 256 << 20;
const MAX_PLAIN: usize = 1 << 30;
/// With [`Scan::big`], per stream and over all (bounded by memory: the decoder holds the base's
/// and the new data's plain texts).
const MAX_STREAM_PLAIN_BIG: usize = if usize::BITS > 32 { 4 << 30 } else { MAX_STREAM_PLAIN };
/// The same over all streams in version 2, which also expands xz streams (on 32-bit targets
/// as much as one allocation can hold: `4 << 30` wrapped to 0 there).
const MAX_PLAIN_XZ: usize = if usize::BITS > 32 { 4 << 30 } else { isize::MAX as usize };

/// How a stream is compressed.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "knobs", derive(Debug))]
enum Kind {
    Deflate = 0,
    Xz = 1,
    /// The zlib stream of a PNG's IDAT chunks.
    Png = 2,
    /// A deflate stream that zlib's deflate writes with the settings its two bytes name
    /// (rebuilt by `ndelta_deflate::zlib`, [`Scan::ZLIB`]).
    Zlib = 3,
    /// A PNG's stream so written: its chunk sizes, zlib header and the settings.
    ZlibPng = 4,
    /// A deflate stream rebuilt from `ndelta_deflate::correct` corrections ([`Scan::CORRECT`]).
    Corrected = 5,
    /// A PNG's stream so rebuilt: its chunk sizes, zlib header and the corrections.
    CorrectedPng = 6,
    /// A deflate stream rebuilt from corrections that also guess from a stream of the base
    /// ([`Scan::FOLLOW`]): the index of that stream among the base's, and the corrections.
    Followed = 7,
    /// A PNG's stream so rebuilt: the index of the base's stream, its chunk sizes, zlib header
    /// and the corrections.
    FollowedPng = 8,
    /// A zstd frame, rebuilt as the zstd tool writes it at the level and libzstd release its
    /// two bytes name ([`Scan::ZSTD`]).
    Zstd = 9,
    /// A deflate stream zlib's deflate writes with the settings its two bytes name, rebuilt
    /// following the tokens of a stream of the base (`ndelta_deflate::zlib::deflate_following`,
    /// [`Scan::ZLIB`]): the index of that stream among the base's, the settings and the
    /// exceptions (where the base's tokens are not taken).
    ZlibFollowed = 10,
}

impl Kind {
    /// Whether it is a PNG's stream.
    const fn png(self) -> bool {
        matches!(self, Self::Png | Self::ZlibPng | Self::CorrectedPng | Self::FollowedPng)
    }

    /// Whether it is compressed by another method than deflate (xz or zstd).
    const fn other_method(self) -> bool {
        matches!(self, Self::Xz | Self::Zstd)
    }

    /// Whether it is rebuilt from corrections.
    const fn corrected(self) -> bool {
        matches!(self, Self::Corrected | Self::CorrectedPng | Self::Followed | Self::FollowedPng)
    }

    /// Minimum bytes a valid rebuilt stream of this kind occupies in the output.
    const fn min_stream_len(self) -> usize {
        match self {
            Self::Xz => 32,
            Self::Zstd => 5,
            Self::Png | Self::ZlibPng | Self::CorrectedPng | Self::FollowedPng => 20,
            Self::Deflate | Self::Zlib | Self::ZlibFollowed | Self::Corrected | Self::Followed => 2,
        }
    }
}

/// A compressed stream in the data: where its compressed bytes are, and its plain text.
struct Stream {
    start: usize,
    len: usize,
    plain: Vec<u8>,
    kind: Kind,
    /// Where a zip entry's name is in the data.
    name: Option<core::ops::Range<usize>>,
    /// Whether it is a PDF's zlib stream.
    pdf: bool,
    /// Where the scan found it (its signature) and where it went on after it.
    scanned: core::ops::Range<usize>,
}

/// An xz stream's magic bytes.
const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";
/// Plain text of xz streams is limited to this per stream (xz archives of whole source trees
/// run to gigabytes; their deflate counterparts stay below `MAX_STREAM_PLAIN`); zstd frames'
/// too.
const MAX_XZ_PLAIN: usize = 2 << 30;
/// A zstd frame's magic bytes.
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

fn u16_at(data: &[u8], i: usize) -> usize {
    usize::from(data[i]) | usize::from(data[i + 1]) << 8
}

/// Where the deflate data of a gzip member or zip entry starting at `i` begins.
fn deflate_start(data: &[u8], i: usize) -> Option<usize> {
    let rest = &data[i..];
    if rest.len() >= 18 && rest[..3] == [0x1f, 0x8b, 8] {
        let flags = rest[3];
        if flags & 0xe0 != 0 {
            return None;
        }
        let mut p = 10;
        if flags & 4 != 0 {
            p += 2 + u16_at(rest, p);
        }
        for name in [8u8, 16] {
            if flags & name != 0 {
                p += rest.get(p..)?.iter().position(|&b| b == 0)? + 1;
            }
        }
        if flags & 2 != 0 {
            p += 2;
        }
        return (p < rest.len()).then_some(i + p);
    }
    if rest.len() >= 30 && rest[..4] == *b"PK\x03\x04" && u16_at(rest, 8) == 8 {
        let p = 30 + u16_at(rest, 26) + u16_at(rest, 28);
        return (p < rest.len()).then_some(i + p);
    }
    None
}

/// Whether `data` holds a control byte that text does not (other than tab, line ends, form feed
/// and escape). Every stream the scan expands has some: the gzip, zip, xz and PNG signatures,
/// and the compressed data of deflate, xz and zstd streams. Data without them is not scanned
/// (six substring searches, 5% of encoding a text pair), as no real stream is there.
pub(crate) fn has_control_bytes(data: &[u8]) -> bool {
    let control = |b: u8| b < 0x20 && !matches!(b, 0x09..=0x0d | 0x1b);
    // Per block, the smallest of two saturating differences: zero exactly for bytes 0-8 and
    // 0x0e-0x1f, the control bytes and escape. Branch-free, so vectorized: 0.5 instructions a byte
    // of text against 1.3 testing 8 bytes at a time. A block with escape is tested byte by byte.
    let (blocks, rest) = data.as_chunks::<256>();
    blocks.iter().any(|block| {
        block.iter().fold(u8::MAX, |low, &b| low.min(b.saturating_sub(8)).min(b.wrapping_sub(0x0e).saturating_sub(0x11))) == 0
            && block.iter().any(|&b| control(b))
    }) || rest.iter().any(|&b| control(b))
}

/// Finds the gzip (`1f 8b 08`) and zip local header (`PK 03 04`) signatures in order, each
/// with a vectorized substring search that runs at most once over every byte.
struct Signatures<'a> {
    data: &'a [u8],
    next: [Option<usize>; 6],
    /// Which of `SIGNATURES` are searched for: the xz and zstd magics, PDF streams and PNG
    /// chunks only if the scan includes them.
    wanted: [bool; 6],
}

const SIGNATURES: [&[u8]; 6] = [&[0x1f, 0x8b, 8], b"PK\x03\x04", XZ_MAGIC, b"stream", b"IDAT", ZSTD_MAGIC];

impl<'a> Signatures<'a> {
    fn new(data: &'a [u8], scan: Scan) -> Self {
        let wanted = [true, true, scan.xz, scan.pdf, scan.png, scan.zstd];
        let mut next = [None; 6];
        for ((next, signature), &wanted) in next.iter_mut().zip(SIGNATURES).zip(&wanted) {
            if wanted {
                *next = ndelta_memmem::find(data, signature);
            }
        }
        Self { data, next, wanted }
    }

    /// The first signature at or after `from`.
    fn at_or_after(&mut self, from: usize) -> Option<usize> {
        for ((next, signature), &wanted) in self.next.iter_mut().zip(SIGNATURES).zip(&self.wanted) {
            if wanted
                && let Some(at) = *next
                && at < from
            {
                *next = ndelta_memmem::find(self.data.get(from..)?, signature).map(|p| from + p);
            }
        }
        self.next.iter().flatten().min().copied()
    }
}

/// Inflates the raw deflate stream at the start of `data`: the bytes it takes and its plain
/// text, if it is a complete stream of at most `limit` bytes of plain text (`stated`: what it is
/// said to hold, a hint for the room to make); `over` set where it holds more.
fn inflate(data: &[u8], limit: usize, stated: Option<usize>, over: &mut bool) -> Option<(usize, Vec<u8>)> {
    let s = match stated {
        Some(size) => ndelta_deflate::inflate::inflate_sized(data, limit, size),
        None => ndelta_deflate::inflate::inflate(data, limit),
    }
    .map_err(|e| *over |= e == ndelta_deflate::Error::Limit)
    .ok()?;
    let mut plain = s.plain.into_owned();
    plain.shrink_to_fit();
    Some((s.consumed, plain))
}

/// Plain text the deflate stream found at `i` may have, and what it is said to have: by its zip
/// header, or for a gzip file by its last four bytes (its last member's size modulo 4 GiB; a
/// hint only). With large streams allowed, a zip entry's may be as large as its header says, any
/// other only the usual size: candidates that fail after inflating gigabytes (a stream inside an
/// executable of a zip) took 2.4 GB on their way to failing.
fn stream_limit(data: &[u8], i: usize, pdf: bool, scan: Scan, stream_max: usize) -> (usize, Option<usize>) {
    let stated = if pdf { None } else { crate::zip::local_entry(&data[i..], 0) };
    // A size beyond the address space (32-bit targets) as the largest, as on 64-bit targets.
    let stated = stated.map(|e| usize::try_from(e.size).unwrap_or(usize::MAX));
    let limit = if scan.big { stated.map_or(MAX_STREAM_PLAIN, |size| size.min(stream_max)) } else { stream_max };
    let gzip = data.last_chunk().filter(|_| i == 0 && data.starts_with(&[0x1f, 0x8b]));
    let gzip = gzip.and_then(|&end| usize::try_from(u32::from_le_bytes(end)).ok());
    (limit, stated.or(gzip).filter(|&size| size > 0))
}

/// Plain text a scan expands per stream and over all streams.
const fn limits(scan: Scan) -> (usize, usize) {
    if scan.big {
        (MAX_STREAM_PLAIN_BIG, MAX_STREAM_PLAIN_BIG)
    } else if scan.xz || scan.zstd {
        (MAX_STREAM_PLAIN, MAX_PLAIN_XZ)
    } else {
        (MAX_STREAM_PLAIN, MAX_PLAIN)
    }
}

/// The compressed streams of `data`, found by the same scan on both sides: deflate streams of
/// gzip members and zip entries, and as `scan` says xz streams, the zlib streams of PDFs and
/// those of PNG images.
///
/// On `threads`, the stream at every signature is first found ahead, as if all the plain text
/// allowed were left: with less left, a scan finds the same stream or none (that it is too
/// large), so the scan below takes those results in order exactly as if it had found them
/// itself, and passes over those inside a stream it took.
///
/// `known`: deflate streams known before (their plain text is taken without inflating).
/// `skips`: ranges of `data` passed over, in order (a signature in one goes on at its end).
fn streams(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>]) -> Vec<Stream> {
    streams_within(data, scan, threads, known, skips, usize::MAX).unwrap_or_default()
}

/// [`streams`] within `budget` bytes (`usize::MAX`: no budget), on one thread: the scan's
/// tables (the copy of `data` the streams are expanded into, twice as it is moved once it
/// holds them, and, for PNG streams, a chain joined, twice as the next is joined beside it, and
/// the chunk index, its chunks counted first: three times as it grows), each
/// stream's plain text three times (as it grows and is expanded) and its entries, and a
/// candidate inflating at most a third of what is left. A candidate that holds more than that, below what the scan allows it, is too large:
/// what the scan would find is not known.
fn streams_within(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>], budget: usize) -> Result<Vec<Stream>, Error> {
    let (stream_max, max_plain) = limits(scan);
    let mut used = 0usize;
    if budget != usize::MAX {
        used = data.len().saturating_mul(2);
        if scan.png {
            used = used.saturating_add(data.len().saturating_mul(2)).saturating_add(idat_count(data).saturating_mul(3 * size_of::<Chunk>()));
        }
    }
    if used > budget {
        return Err(Error::TooLarge);
    }
    let idat = Idat::new(if scan.png { data } else { &[] });
    let mut ahead = found_ahead(data, scan, threads, known, skips, &idat);
    let mut joined = Joined::NEW;
    let mut found = Vec::new();
    let mut total = 0;
    let mut signatures = Signatures::new(data, scan);
    let mut i = 0;
    let mut k = 0;
    let mut skip = Skips::new(skips);
    while i < data.len() && total < max_plain {
        let Some(next) = signatures.at_or_after(i) else {
            break;
        };
        i = next;
        if let Some(end) = skip.over(i) {
            i = end;
            continue;
        }
        let left = max_plain - total;
        while ahead.get(k).is_some_and(|a| a.0 < i) {
            ahead[k].1 = None;
            k += 1;
        }
        let cap = if budget == usize::MAX { budget } else { (budget - used) / 3 };
        let mut over = false;
        let stream = match ahead.get_mut(k).filter(|a| a.0 == i).and_then(|a| a.1.take()) {
            Some(stream) => stream.filter(|s| s.0.plain.len() <= left),
            None => stream_at(data, i, scan, (stream_max, left, cap), known, (&idat, Some(&mut joined)), &mut over),
        };
        if over {
            return Err(Error::TooLarge);
        }
        let Some((stream, end)) = stream else {
            i += 1;
            continue;
        };
        total += stream.plain.len();
        used = used.saturating_add(3 * (stream.plain.len() + size_of::<Stream>()) + 48);
        if used > budget {
            return Err(Error::TooLarge);
        }
        found.push(stream);
        i = end;
    }
    Ok(found)
}

/// Signatures (where) and the stream found at each (what [`stream_at`] gives with all the
/// plain text allowed left; `None`: not tried).
type Ahead = Vec<(usize, Option<Option<(Stream, usize)>>)>;

/// Data at least this long is scanned on more than one thread: a thread costs about as much to
/// start as inflating a few KiB.
const PARALLEL_SCAN: usize = 1 << 16;

/// The streams at every signature of `data` (see [`streams`]), found on `threads` (none on
/// one). Large streams' (`Scan::big`) are not: on several threads at once they would take
/// gigabytes each. Once those found hold as much plain text as a scan takes, the rest are not
/// tried (a scan stops there).
fn found_ahead(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>], idat: &Idat) -> Ahead {
    if threads < 2 || scan.big || data.len() < PARALLEL_SCAN {
        return Vec::new();
    }
    let mut at = Vec::new();
    let mut signatures = Signatures::new(data, scan);
    let mut from = 0;
    let mut skip = Skips::new(skips);
    while let Some(next) = signatures.at_or_after(from) {
        if let Some(end) = skip.over(next) {
            from = end;
            continue;
        }
        // Not a PNG stream whose chain joins later chunks: the scan below takes those in order
        // through one `Joined`, so converging heads share their tail instead of walking it per
        // head on parallel threads.
        let chained = || idat.find(next).is_some_and(|k| idat.chunks[k].next != NO_CHUNK);
        if may_start(data, next, scan) && !(scan.png && data[next..].starts_with(b"IDAT") && chained()) {
            at.push(next);
        }
        from = next + 1;
    }
    if at.len() < 2 {
        return Vec::new();
    }
    let (stream_max, max_plain) = limits(scan);
    let held = core::sync::atomic::AtomicUsize::new(0);
    let found = crate::parallel(at.len(), threads, |k| {
        if held.load(core::sync::atomic::Ordering::Relaxed) >= max_plain {
            return None;
        }
        let stream = stream_at(data, at[k], scan, (stream_max, max_plain, usize::MAX), known, (idat, None), &mut false);
        if let Some((s, _)) = &stream {
            held.fetch_add(s.plain.len(), core::sync::atomic::Ordering::Relaxed);
        }
        Some(stream)
    });
    at.into_iter().zip(found).collect()
}

/// Ranges a scan passes over, met in order.
struct Skips<'a> {
    ranges: &'a [core::ops::Range<usize>],
}

impl<'a> Skips<'a> {
    fn new(ranges: &'a [core::ops::Range<usize>]) -> Self {
        Self { ranges }
    }

    /// The end of the range holding `i`, if one does (`i` never less than before).
    fn over(&mut self, i: usize) -> Option<usize> {
        while self.ranges.first().is_some_and(|r| r.end <= i) {
            self.ranges = &self.ranges[1..];
        }
        self.ranges.first().filter(|r| r.start <= i).map(|r| r.end)
    }
}

/// Whether a stream may start at the signature at `i`: [`stream_at`]'s tests before it
/// inflates (a PNG's first IDAT chunk starts with the zlib header).
fn may_start(data: &[u8], i: usize, scan: Scan) -> bool {
    let rest = &data[i..];
    if (scan.xz && rest.starts_with(XZ_MAGIC)) || (scan.zstd && rest.starts_with(ZSTD_MAGIC)) {
        return true;
    }
    if scan.png && rest.starts_with(b"IDAT") {
        #[cfg(any(all(test, feature = "std"), feature = "research"))]
        count_idat_step(data);
        return rest.get(4..6).is_some_and(|h| zlib_header(h[0], h[1]));
    }
    if scan.pdf && rest.starts_with(b"stream") {
        return pdf_zlib_start(data, i).is_some();
    }
    deflate_start(data, i).is_some()
}

/// The candidates of `data` in order (scan flag 256): the signatures where a stream may start
/// ([`may_start`]), found without inflating. A gzip header's name and comment end at the NULs
/// a memo of those found so far gives ([`Nuls`]), so that data of many gzip headers without one
/// is walked in linear time, not searched to its end at each.
struct Candidates<'a> {
    data: &'a [u8],
    scan: Scan,
    signatures: Signatures<'a>,
    from: usize,
    nuls: Nuls,
}

impl<'a> Candidates<'a> {
    fn new(data: &'a [u8], scan: Scan) -> Self {
        Self { data, scan, signatures: Signatures::new(data, scan), from: 0, nuls: Nuls::default() }
    }

    /// Whether the gzip header at `i` ends before the data does ([`deflate_start`]).
    fn gzip(&mut self, i: usize) -> bool {
        let rest = &self.data[i..];
        if rest.len() < 18 || rest[3] & 0xe0 != 0 {
            return false;
        }
        let flags = rest[3];
        let mut p = i + 10;
        if flags & 4 != 0 {
            p += 2 + u16_at(rest, 10);
        }
        for name in [8u8, 16] {
            if flags & name != 0 {
                let Some(nul) = self.nuls.at_or_after(self.data, p) else {
                    return false;
                };
                p = nul + 1;
            }
        }
        if flags & 2 != 0 {
            p += 2;
        }
        p < self.data.len()
    }
}

impl Iterator for Candidates<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        loop {
            let i = self.signatures.at_or_after(self.from)?;
            self.from = i + 1;
            self.nuls.forget_before(i);
            let candidate = if self.data[i..].starts_with(&[0x1f, 0x8b, 8]) { self.gzip(i) } else { may_start(self.data, i, self.scan) };
            if candidate {
                return Some(i);
            }
        }
    }
}

/// The NULs of some data found so far, from the current candidate on ([`Candidates::gzip`]):
/// each byte is searched once. At most those within a gzip header's extra field (64 KiB) of
/// the candidate are held.
#[derive(Default)]
struct Nuls {
    /// Their positions, in order.
    found: alloc::collections::VecDeque<usize>,
    /// The data before this was searched: its NULs not in `found` are before the candidate.
    searched: usize,
}

impl Nuls {
    /// The first NUL of `data` at or after `p`.
    fn at_or_after(&mut self, data: &[u8], p: usize) -> Option<usize> {
        let k = self.found.partition_point(|&nul| nul < p);
        if let Some(&nul) = self.found.get(k) {
            return Some(nul);
        }
        loop {
            let Some(at) = data.get(self.searched..).and_then(|rest| ndelta_memmem::find_byte(rest, 0)) else {
                self.searched = self.searched.max(data.len());
                return None;
            };
            let nul = self.searched + at;
            self.found.push_back(nul);
            self.searched = nul + 1;
            if nul >= p {
                return Some(nul);
            }
        }
    }

    /// Forgets the NULs before `i`: the gzip headers asked about later start at `i` or after.
    fn forget_before(&mut self, i: usize) {
        while self.found.front().is_some_and(|&nul| nul < i) {
            self.found.pop_front();
        }
    }
}

/// The skip list (scan flag 256) of `base`, whose scan without one takes `streams`, for those
/// `skip` marks: each skipped stream's candidates are skipped and each other stream's first one
/// is kept; the rest (the scan tries them and finds none, or they are inside a stream it takes)
/// take whichever mark codes shorter, and the shorter form is written (form 0 on a tie).
/// Empty where nothing is skipped.
fn skip_list(base: &[u8], scan: Scan, streams: &[Stream], skip: &[bool]) -> Vec<u8> {
    if !skip.contains(&true) {
        return Vec::new();
    }
    // The candidates whose mark matters, by index, with it (true: skipped).
    let mut marks: Vec<(usize, bool)> = Vec::new();
    let mut k = 0;
    for (j, c) in Candidates::new(base, scan).enumerate() {
        while streams.get(k).is_some_and(|s| s.scanned.end <= c) {
            k += 1;
        }
        let Some(s) = streams.get(k) else {
            break;
        };
        if if skip[k] { c >= s.scanned.start } else { c == s.scanned.start } {
            marks.push((j, skip[k]));
        }
    }
    debug_assert_eq!(marks.iter().filter(|m| !m.1).count(), skip.iter().filter(|&&s| !s).count(), "every kept stream starts at a candidate");
    // Form 0: the kept candidates (the rest skipped).
    let kept: Vec<usize> = marks.iter().filter(|m| !m.1).map(|m| m.0).collect();
    let mut list = Vec::new();
    write_varint(&mut list, (kept.len() as u64) << 1);
    let mut next = 0;
    for &j in &kept {
        write_varint(&mut list, (j - next) as u64);
        next = j + 1;
    }
    // Form 1: runs, alternately kept and skipped, each changing at a candidate whose mark matters.
    let mut flips = Vec::new();
    let mut skipping = false;
    for &(j, skipped) in &marks {
        if skipped != skipping {
            flips.push(j);
            skipping = skipped;
        }
    }
    let mut runs = Vec::new();
    write_varint(&mut runs, (flips.len() as u64) << 1 | 1);
    let mut from = 0;
    for &j in &flips {
        write_varint(&mut runs, (j - from) as u64);
        from = j;
    }
    if runs.len() < list.len() { runs } else { list }
}

/// The skip list of a container header (scan flag 256) as the ranges of `base` its scan passes
/// over: from each run of skipped candidates to the next kept one, or to the base's end. The
/// candidates are walked up to the one after the last the list names; the memory taken is in
/// proportion to the list.
fn read_skips(delta: &[u8], pos: &mut usize, base: &[u8], scan: Scan) -> Result<Vec<core::ops::Range<usize>>, Error> {
    let (flips, runs) = skip_flips(delta, pos)?;
    let mut ranges = Vec::new();
    let mut candidates = Candidates::new(base, scan);
    let (mut f, mut j, mut start) = (0, 0, None);
    while f < flips.len() {
        let Some(c) = candidates.next() else {
            // Past the last candidate: only a flip at the count of candidates is valid, in form
            // 0 (form 1's runs end before it: the mark after the last run is implied).
            if runs || flips[f..].iter().any(|&at| at != j) {
                return Err(Error::Corrupt);
            }
            break;
        };
        if flips[f] == j {
            match start.take() {
                Some(from) => ranges.push(from..c),
                None => start = Some(c),
            }
            f += 1;
        }
        j += 1;
    }
    if let Some(from) = start {
        ranges.push(from..base.len());
    }
    // Encoders write a list only to skip a stream.
    if ranges.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok(ranges)
}

/// The skip list of a container header as the candidate indexes where the mark changes, from
/// kept at the first (no base needed: [`read_skips`] matches them with the base's candidates).
fn skip_flips(delta: &[u8], pos: &mut usize) -> Result<(Vec<usize>, bool), Error> {
    let head = read_varint_at(delta, pos)?;
    trace!("skip list form", head & 1);
    let count = usize::try_from(head >> 1).map_err(|_| Error::Corrupt)?;
    // Each entry takes a byte at least.
    if count > delta.len().saturating_sub(*pos) {
        return Err(Error::Truncated);
    }
    // Form 1 with no run skips nothing (form 0 keeping none is the list skipping all).
    if head & 1 == 1 && count == 0 {
        return Err(Error::Corrupt);
    }
    // The candidate indexes where the mark changes, from kept at the first.
    let mut flips: Vec<usize> = Vec::with_capacity(count.saturating_mul(2).saturating_add(1).min(4096));
    if head & 1 == 0 {
        // Kept candidates: skipped from the first, kept at each listed one (a flip at an index
        // flipped at already cancels it).
        let flip = |flips: &mut Vec<usize>, at: usize| {
            if flips.last() == Some(&at) {
                flips.pop();
            } else {
                flips.push(at);
            }
        };
        flip(&mut flips, 0);
        let mut next = 0usize;
        for _ in 0..count {
            let at = next.checked_add(read_usize(delta, pos)?).ok_or(Error::Corrupt)?;
            next = at.checked_add(1).ok_or(Error::Corrupt)?;
            flip(&mut flips, at);
            flip(&mut flips, next);
        }
    } else {
        let mut at = 0usize;
        for e in 0..count {
            let run = read_usize(delta, pos)?;
            if e > 0 && run == 0 {
                return Err(Error::Corrupt);
            }
            at = at.checked_add(run).ok_or(Error::Corrupt)?;
            flips.push(at);
        }
    }
    Ok((flips, head & 1 == 1))
}

/// The stream at the signature at `i`, if one of at most `left` bytes of plain text is there,
/// and where the scan goes on after it. Any larger `left` finds the same stream. At most `cap`
/// bytes are inflated: `over` is set where a candidate holds more, below what `left` allows.
fn stream_at(
    data: &[u8],
    i: usize,
    scan: Scan,
    (stream_max, left, cap): (usize, usize, usize),
    known: Option<Known<'_>>,
    (idat, joined): (&Idat, Option<&mut Joined>),
    over: &mut bool,
) -> Option<(Stream, usize)> {
    let other = |len, plain, kind| (Stream { start: i, len, plain, kind, name: None, pdf: false, scanned: i..i + len }, i + len);
    let mut hit = false;
    let (found, most) = if scan.xz && data[i..].starts_with(XZ_MAGIC) {
        let most = MAX_XZ_PLAIN.min(left);
        (xz_inflate(&data[i..], most.min(cap), &mut hit).map(|(len, plain)| other(len, plain, Kind::Xz)), most)
    } else if scan.zstd && data[i..].starts_with(ZSTD_MAGIC) {
        let most = MAX_XZ_PLAIN.min(left);
        (zstd_inflate(&data[i..], most.min(cap), &mut hit).map(|(len, plain)| other(len, plain, Kind::Zstd)), most)
    } else if scan.png && data[i..].starts_with(b"IDAT") {
        let most = stream_max.min(left);
        (png_stream_at(data, i, most.min(cap), idat, joined, &mut hit), most)
    } else {
        let pdf = scan.pdf && data[i..].starts_with(b"stream");
        let start = if pdf { pdf_zlib_start(data, i) } else { deflate_start(data, i) }?;
        let (limit, stated) = stream_limit(data, i, pdf, scan, stream_max);
        let most = limit.min(left);
        let found = match known.and_then(|known| known(&data[start..], most)) {
            Some(found) => Some(found),
            None => inflate(&data[start..], most.min(cap), stated, &mut hit),
        };
        let name = data[i..].starts_with(b"PK\x03\x04").then(|| i + 30..i + 30 + u16_at(data, i + 26));
        let found = found.filter(|f| f.0 >= MIN_STREAM).map(|(len, plain)| (Stream { start, len, plain, kind: Kind::Deflate, name, pdf, scanned: i..start + len }, start + len));
        (found, most)
    };
    *over |= hit && cap < most;
    found
}

/// Decodes the xz stream at the start of `data`: the bytes it takes and its plain text, if it
/// is a complete stream of at most `limit` bytes of plain text; `over` set where it holds more.
#[cfg(feature = "xz")]
fn xz_inflate(data: &[u8], limit: usize, over: &mut bool) -> Option<(usize, Vec<u8>)> {
    ndelta_xz::decode_within(data, limit, over)
}

#[cfg(not(feature = "xz"))]
fn xz_inflate(_: &[u8], _: usize, _: &mut bool) -> Option<(usize, Vec<u8>)> {
    None
}

/// Decodes the zstd frame at the start of `data`: the bytes it takes and its content, if it is
/// a complete frame of at most `limit` bytes of content; `over` set where it holds more.
#[cfg(feature = "zstd")]
fn zstd_inflate(data: &[u8], limit: usize, over: &mut bool) -> Option<(usize, Vec<u8>)> {
    let mut plain = Vec::new();
    let len = ndelta_zstd::decode_frame(data, limit, &mut plain).map_err(|e| *over |= e == ndelta_zstd::Error::TooLarge).ok()?;
    Some((len, plain))
}

#[cfg(not(feature = "zstd"))]
fn zstd_inflate(_: &[u8], _: usize, _: &mut bool) -> Option<(usize, Vec<u8>)> {
    None
}

/// The libzstd releases whose frames are rebuilt, by the byte that names them.
#[cfg(feature = "zstd")]
const ZSTD_VERSIONS: [ndelta_zstd::Libzstd; ZSTD_RELEASES as usize] = [ndelta_zstd::Libzstd::V1_5_7, ndelta_zstd::Libzstd::V1_5_6];

/// The zstd frame of `plain` the zstd tool writes at `params`: level and libzstd release (on
/// up to `threads` threads, one per job of the tool's; the frame is the same).
#[cfg(feature = "zstd")]
fn zstd_deflate(plain: &[u8], params: &[u8], (threads, limit): (usize, usize)) -> Option<Vec<u8>> {
    let [level, version] = *params else { return None };
    let version = *ZSTD_VERSIONS.get(usize::from(version))?;
    ndelta_zstd::compress_stream_threads(plain, i32::from(level), version, (threads, limit))
}

#[cfg(not(feature = "zstd"))]
fn zstd_deflate(_: &[u8], _: &[u8], _: (usize, usize)) -> Option<Vec<u8>> {
    None
}

/// The level and release (as [`zstd_deflate`] takes them) that make the zstd `frame` again
/// from `plain`, if any does: the levels whose window its header names, the latest release
/// first.
#[cfg(feature = "zstd")]
fn zstd_params(frame: &[u8], plain: &[u8], threads: usize, slow: bool) -> Option<[u8; 2]> {
    for &level in zstd_levels(frame, slow)? {
        for version in [0u8, 1] {
            let params = [level, version];
            // The first 512 KiB first: a wrong level or release rarely gets past them.
            if ndelta_zstd::stream_starts_as(plain, i32::from(level), ZSTD_VERSIONS[usize::from(version)], frame) == Some(false) {
                continue;
            }
            if zstd_deflate(plain, &params, (threads, usize::MAX)).as_deref() == Some(frame) {
                return Some(params);
            }
        }
    }
    None
}

#[cfg(not(feature = "zstd"))]
fn zstd_params(_: &[u8], _: &[u8], _: usize, _: bool) -> Option<[u8; 2]> {
    None
}

/// The zstd tool's levels that may have written `frame`, by its header (the high ones only if
/// `slow`): none for frames no level rebuilds here.
fn zstd_levels(frame: &[u8], slow: bool) -> Option<&'static [u8]> {
    // Frames of the zstd tool reading a pipe: a checksum, no content size, a window.
    let descriptor = *frame.get(4)?;
    if descriptor != 0x04 {
        return None;
    }
    let window_log = u32::from(*frame.get(5)? >> 3) + 10;
    match window_log {
        // Its default level (3) and level 4 rebuild at about 150 MB/s, the high levels at
        // 1–6 MB/s: those only where asked (`Options::zstd_high`).
        21 => Some(&[3, 4]),
        _ if !slow => None,
        22 => Some(&[16]),
        23 => Some(&[19, 18, 17]),
        25 => Some(&[20]),
        26 => Some(&[21]),
        _ => None,
    }
}

/// How an xz stream was made: the preset (`0x80` set for extreme) and integrity check of the
/// xz tools, and the block size of their multithreaded encoder (0: one block, without sizes in
/// its header, as the single-threaded encoder writes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct XzParams {
    preset: u8,
    check: u8,
    block_size: u64,
}

impl XzParams {
    fn write(self, out: &mut Vec<u8>) {
        out.push(self.preset);
        out.push(self.check);
        write_varint(out, self.block_size);
    }

    fn read(data: &[u8]) -> Result<Self, Error> {
        let (&preset, rest) = data.split_first().ok_or(Error::Truncated)?;
        let (&check, rest) = rest.split_first().ok_or(Error::Truncated)?;
        let (block_size, used) = read_varint(rest)?;
        if used != rest.len() || preset & 0x7f > 9 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            preset,
            check,
            block_size,
        })
    }
}

/// The xz stream of `plain` made with `params`, on `threads` threads taking up to `memory` more
/// for themselves ([`crate::Limits::xz_memory`]; the output of the multithreaded encoder does
/// not depend on how many).
#[cfg(feature = "xz")]
fn xz_deflate(plain: &[u8], params: XzParams, threads: usize, (memory, limit): (usize, usize)) -> Option<Vec<u8>> {
    let params = xz_tool_params(params);
    // Fewer threads rather than gigabytes at the high presets; the output is the same.
    ndelta_xz::encode_threads(plain, params, (threads.max(1), memory), limit)
}

/// The xz tools' settings of `params`.
#[cfg(feature = "xz")]
fn xz_tool_params(params: XzParams) -> ndelta_xz::Params {
    ndelta_xz::Params { level: params.preset & 0x7f, extreme: params.preset & 0x80 != 0, check: params.check, block_size: params.block_size }
}

#[cfg(not(feature = "xz"))]
fn xz_deflate(_: &[u8], _: XzParams, _: usize, _: (usize, usize)) -> Option<Vec<u8>> {
    None
}

/// The LZMA2 dictionary size byte of a preset ([`XZ_PRESETS`]).
#[cfg(feature = "xz")]
fn xz_dict_byte(preset: u8) -> u8 {
    ndelta_xz::preset_dict_byte(preset & 0x7f, preset & 0x80 != 0)
}

#[cfg(not(feature = "xz"))]
fn xz_dict_byte(_: u8) -> u8 {
    0
}

/// The dictionary size byte of the first block of the xz `stream`.
#[cfg(feature = "xz")]
fn xz_stream_dict_byte(stream: &[u8]) -> Option<u8> {
    ndelta_xz::first_block_dict_byte(stream)
}

#[cfg(not(feature = "xz"))]
fn xz_stream_dict_byte(_: &[u8]) -> Option<u8> {
    None
}


/// Presets to try, the likeliest first (`xz -6e` makes the Linux kernel's tarballs).
const XZ_PRESETS: [u8; 20] = [
    0x86, 0x89, 6, 9, 0x87, 0x88, 0x85, 0x84, 7, 8, 5, 4, 3, 2, 1, 0, 0x83, 0x82, 0x81, 0x80,
];
/// Candidates are first compared on the stream of this much plain text, in the first bytes of
/// their compressed data (inside the first LZMA2 chunk, which spans at most 2 MiB).
const XZ_PROBE: usize = 5 << 19;
const XZ_PROBE_BYTES: usize = 1 << 14;

/// Where the compressed data of the first block of an xz stream starts.
fn xz_data_start(stream: &[u8]) -> Option<usize> {
    Some(12 + (usize::from(*stream.get(12)?) + 1) * 4)
}

/// The uncompressed size of the first block in the index of the xz `stream`, if it has more
/// than one block.
fn xz_first_block(stream: &[u8]) -> Option<u64> {
    let footer = stream.len().checked_sub(12)?;
    let backward = u32::from_le_bytes(stream.get(footer + 4..footer + 8)?.try_into().ok()?);
    let index = footer.checked_sub((usize::try_from(backward).ok()? + 1) * 4)?;
    let records = stream.get(index + 1..footer)?;
    let (count, used) = read_varint(records).ok()?;
    let (_, unpadded) = read_varint(records.get(used..)?).ok()?;
    let (size, _) = read_varint(records.get(used + unpadded..)?).ok()?;
    (count > 1).then_some(size)
}

/// The parameters that make `stream` again from `plain`, if the xz tools' presets do.
fn xz_params(stream: &[u8], plain: &[u8], threads: usize, memory: usize) -> Option<XzParams> {
    let check = *stream.get(7)? & 0x0f;
    let sizes = *stream.get(13)? & 0x80 != 0;
    let block_size = if sizes {
        xz_first_block(stream).unwrap_or(plain.len() as u64).max(1)
    } else {
        0
    };
    let original = stream.get(xz_data_start(stream)?..)?;
    let probe_len = plain.len().min(XZ_PROBE);
    let probe = &plain[..probe_len];
    let original_dict = xz_stream_dict_byte(stream);
    let found = XZ_PRESETS.into_iter().find(|&preset| {
        let params = XzParams {
            preset,
            check,
            block_size,
        };
        // Research (`NDT_XZDICT=2`): only presets of the stream's dictionary size, which finds
        // streams the search misses (gmp and findutils `.tar.xz`: deltas 43x and 5x smaller at
        // level 4); `NDT_XZDICT=0` without the check after it.
        if crate::tune::get("XZDICT", 1) == 2 && original_dict.is_some_and(|d| xz_dict_byte(preset) != d) {
            return false;
        }
        let Some(made) = xz_deflate(probe, params, 1, (memory, usize::MAX)) else {
            return false;
        };
        if probe_len == plain.len() {
            return made == stream;
        }
        let Some(data) = xz_data_start(&made).and_then(|at| made.get(at..)) else {
            return false;
        };
        let n = XZ_PROBE_BYTES.min(data.len()).min(original.len());
        n > 0 && data[..n] == original[..n]
    })?;
    // The probe compares the coded data, not the block header: a preset of another dictionary
    // size codes the first 2.5 MiB alike but never makes the stream (its header names its own
    // size): no rebuild of all of it to find out (coreutils, findutils and gmp `.tar.xz`, made
    // at presets 7-9: 100-260G instructions per encode for nothing).
    if original_dict.is_some_and(|d| xz_dict_byte(found) != d) && crate::tune::get("XZDICT", 1) >= 1 {
        return None;
    }
    let params = XzParams {
        preset: found,
        check,
        block_size,
    };
    (xz_deflate(plain, params, threads, (memory, usize::MAX))? == stream).then_some(params)
}

/// The base with the plain texts of its `streams` appended (taken out of them), and where
/// each one went, in memory of exactly its size (grown by doubling it was up to twice that: a
/// 47 MB tar.gz's 331 MB for 212).
fn expanded(base: &[u8], streams: &mut [Stream]) -> (Vec<u8>, Vec<core::ops::Range<usize>>) {
    let total = streams.iter().fold(base.len(), |n, s| n + s.plain.len());
    let mut out = base.to_vec();
    let ranges = streams
        .iter_mut()
        .map(|s| {
            let at = out.len();
            append_plain(&mut out, core::mem::take(&mut s.plain), total);
            at..out.len()
        })
        .collect();
    (out, ranges)
}

/// Appends a stream's plain text to `out`, which will hold at most `total` bytes. Plain texts
/// can run to gigabytes: one larger than what is in `out` keeps its own memory, with `out`
/// moved in front of it, instead of being copied while both exist (a 1.7 GB kernel tar: 1.7 GB
/// less at the peak).
fn append_plain(out: &mut Vec<u8>, plain: Vec<u8>, total: usize) {
    if plain.len() > out.len() {
        let mut whole = plain;
        make_room(&mut whole, out.len(), total);
        whole.splice(0..0, out.iter().copied());
        *out = whole;
    } else {
        make_room(out, plain.len(), total);
        out.extend_from_slice(&plain);
    }
}

/// Room in `v` for `more` bytes, made by doubling as `Vec` does but never past `total` bytes:
/// at every step no more than doubling makes, and none to spare at the end.
fn make_room(v: &mut Vec<u8>, more: usize, total: usize) {
    let need = v.len().saturating_add(more);
    if v.capacity() < need {
        v.reserve_exact(v.capacity().saturating_mul(2).min(total).max(need) - v.len());
    }
}

/// The maps of one base stream in filters 4 and 5: its index, their kind and their bytes.
pub(crate) type RemapTable<'a> = (usize, u8, &'a [u8]);

/// Kinds of maps (0 and 2, DEX maps without an offset map, are retired: FORMAT.md).
const CLASS_MAPS: u8 = 1;
/// DEX maps with an offset map (as filter [`crate::filter::DEX_OFFSETS`]).
const DEX_OFFSET_MAPS: u8 = 3;

/// Maps of a base stream's references into the numbering of the new stream paired with it.
enum Maps {
    Dex(crate::dex::Maps),
    Class(crate::jclass::Maps),
}

impl Maps {
    fn kind(&self) -> u8 {
        match self {
            Self::Dex(_) => DEX_OFFSET_MAPS,
            Self::Class(_) => CLASS_MAPS,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Dex(maps) => crate::dex::write_maps(maps, out),
            Self::Class(maps) => crate::jclass::write_maps(maps, out),
        }
    }

    fn remap(&self, base: &[u8]) -> Vec<u8> {
        match self {
            Self::Dex(maps) => crate::dex::remap(base, maps),
            Self::Class(maps) => crate::jclass::remap(base, maps),
        }
    }

    fn remap_from(kind: u8, table: &[u8], base: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
        match kind {
            DEX_OFFSET_MAPS => {
                trace!("remap kind", u64::from(kind));
                crate::dex::remap_from(table, base, lim)
            }
            CLASS_MAPS => {
                trace!("remap kind", u64::from(kind));
                // The constant pool's offsets and map, at most 65,536 each.
                let _held = lim.take(768 << 10)?;
                let maps = crate::jclass::read_maps(table, base)?;
                Ok(crate::jclass::remap(base, &maps))
            }
            // 0 and 2 retired, the others kept for later versions.
            _ => Err(Error::UnsupportedVersion),
        }
    }
}

/// A remapping in the expanded base: the index of a base stream and its maps.
type DexPair = (usize, crate::dex::Maps);

/// Pairs the class files among the `new` streams (plain texts and zip entry names) with the
/// base's of the same name, and returns the maps of those whose numbering changed, by base
/// stream index.
fn class_pairs(
    base: (&[&[u8]], &[Option<&[u8]>]),
    new: (&[&[u8]], &[Option<&[u8]>]),
    threads: usize,
) -> Vec<(usize, Maps)> {
    // Inserted one by one (the last of a name wins, as collecting would keep it): collecting
    // sorts them first, with a sort of its own (code size).
    let mut by_name: BTreeMap<&[u8], usize> = BTreeMap::new();
    for k in (0..base.0.len()).filter(|&k| crate::jclass::is_class(base.0[k])) {
        if let Some(name) = base.1[k] {
            by_name.insert(name, k);
        }
    }
    let mut pairs: Vec<(usize, &[u8])> = (0..new.0.len())
        .filter(|&j| crate::jclass::is_class(new.0[j]))
        .filter_map(|j| Some((*by_name.get(new.1[j]?)?, new.0[j])))
        .collect();
    pairs.sort_unstable_by_key(|&(k, _)| k);
    pairs.dedup_by_key(|&mut (k, _)| k);
    let maps = parallel_map(&pairs, threads, |&(k, plain)| {
        crate::jclass::maps(base.0[k], plain).filter(|m| !m.is_identity())
    });
    pairs
        .iter()
        .zip(maps)
        .filter_map(|(&(k, _), maps)| Some((k, Maps::Class(maps?))))
        .collect()
}

/// Pairs the DEX files among `new` streams with those of the base (`base_plains`), the
/// closest in size first, and returns the maps of those whose numbering changed, by base
/// stream index.
fn dex_pairs(base_plains: &[&[u8]], new: &[&[u8]], threads: usize) -> Vec<DexPair> {
    let mut free: Vec<usize> = (0..base_plains.len())
        .filter(|&k| crate::dex::is_dex(base_plains[k]))
        .collect();
    let wanted: Vec<&[u8]> = new
        .iter()
        .copied()
        .filter(|p| crate::dex::is_dex(p))
        .collect();
    // The largest first: they have the most to gain.
    let order = crate::order_by_key(wanted.len(), |k| !(wanted[k].len() as u64));
    let wanted = crate::in_order(wanted, &order);
    let mut pairs = Vec::new();
    for plain in wanted {
        let Some(at) =
            (0..free.len()).min_by_key(|&j| base_plains[free[j]].len().abs_diff(plain.len()))
        else {
            break;
        };
        pairs.push((free.swap_remove(at), plain));
    }
    let maps = parallel_map(&pairs, threads, |&(k, plain)| {
        crate::dex::maps(base_plains[k], plain).filter(|m| !m.is_identity())
    });
    let found: Vec<DexPair> = pairs
        .iter()
        .zip(maps)
        .filter_map(|(&(k, _), maps)| Some((k, maps?)))
        .collect();
    // Each base stream once: any sort gives this order.
    let order = crate::order_by_key(found.len(), |j| found[j].0 as u64);
    crate::in_order(found, &order)
}

/// The bytes and plain text of a known deflate stream that data starts with, if it has at most
/// so much plain text: what inflating the data would give ([`streams`]). A function: the
/// decoder, which knows none, has none of the code.
type Known<'a> = &'a (dyn Fn(&[u8], usize) -> Option<(usize, Vec<u8>)> + Sync);

/// Deflate streams of the base by their first compressed bytes. A stream of the new data that
/// is one of them byte for byte inflates to that one's plain text, which is taken instead
/// (most entries of a new release's zip are its base's, unchanged).
struct BaseStreams<'a> {
    base: &'a [u8],
    streams: &'a [Stream],
    /// The first bytes of each, and its index in `streams`; sorted.
    by_start: Vec<([u8; 16], usize)>,
}

impl<'a> BaseStreams<'a> {
    fn new(base: &'a [u8], streams: &'a [Stream]) -> Self {
        let mut by_start: Vec<_> = streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == Kind::Deflate)
            .filter_map(|(k, s)| Some((*base[s.start..s.start + s.len].first_chunk()?, k)))
            .collect();
        by_start.sort_unstable();
        Self { base, streams, by_start }
    }

    /// The bytes and plain text of the base's stream `data` starts with, if that has at most
    /// `limit` bytes of plain text: what inflating `data` gives.
    fn plain(&self, data: &[u8], limit: usize) -> Option<(usize, Vec<u8>)> {
        let key = data.first_chunk::<16>()?;
        let from = self.by_start.partition_point(|(start, _)| start < key);
        self.by_start[from..].iter().take_while(|(start, _)| start == key).find_map(|&(_, k)| {
            let s = &self.streams[k];
            (s.plain.len() <= limit && data.starts_with(&self.base[s.start..s.start + s.len])).then(|| (s.len, s.plain.clone()))
        })
    }
}

/// The streams of `new` and of `base`, and the scan the layer names: what `wanted` allows and
/// either side holds (a scan without a kind finds the same streams of the other kinds).
fn scan_both(base: &[u8], new: &[u8], wanted: Scan, threads: usize) -> (Vec<Stream>, Vec<Stream>, Scan) {
    let base_streams = streams(base, wanted, threads, None, &[]);
    let known = BaseStreams::new(base, &base_streams);
    let found = streams(new, wanted, threads, Some(&|data, limit| known.plain(data, limit)), &[]);
    let all = || found.iter().chain(&base_streams);
    let used = Scan {
        xz: wanted.xz && all().any(|s| s.kind == Kind::Xz),
        pdf: wanted.pdf && all().any(|s| s.pdf),
        png: wanted.png && all().any(|s| s.kind == Kind::Png),
        zlib: false,
        correct: false,
        follow: false,
        zstd: wanted.zstd && all().any(|s| s.kind == Kind::Zstd),
        big: wanted.big,
        skips: false,
    };
    let total: usize = all().map(|s| s.plain.len()).sum();
    if !wanted.big && (wanted.xz || wanted.zstd) && !(used.xz || used.zstd) && total >= MAX_PLAIN {
        // Without xz streams or zstd frames the scan stops at less plain text.
        let base_streams = streams(base, used, threads, None, &[]);
        let known = BaseStreams::new(base, &base_streams);
        return (streams(new, used, threads, Some(&|data, limit| known.plain(data, limit)), &[]), base_streams, used);
    }
    (found, base_streams, used)
}

/// A stream the encoder expands: the bytes before it, its kind, its plain text's length and
/// the length of what rebuilds it.
type Expanded = (usize, Kind, usize, usize);

fn write_header(out: &mut Vec<u8>, new_len: usize, manifest: &[Expanded], scan: Scan, skips: &[u8]) {
    out.push(CONTAINER_SCAN_BYTE);
    write_varint(out, scan.flags());
    write_varint(out, new_len as u64);
    write_varint(out, manifest.len() as u64);
    for &(gap, kind, plain, corrections) in manifest {
        write_varint(out, gap as u64);
        out.push(kind as u8);
        write_varint(out, plain as u64);
        write_varint(out, corrections as u64);
    }
    if scan.skips {
        out.extend_from_slice(skips);
    }
}

/// Filter 5 in front of a container delta: the maps of `pairs`, whose base streams (at `ranges`
/// in `base_plain`) are remapped in place.
fn write_remaps(
    out: &mut Vec<u8>,
    pairs: &[(usize, Maps)],
    base_plain: &mut [u8],
    ranges: &[core::ops::Range<usize>],
) {
    if pairs.is_empty() {
        return;
    }
    out.push(crate::filter::FILTER_BYTE);
    write_varint(out, crate::filter::CONTAINER_REMAPS);
    write_varint(out, pairs.len() as u64);
    let mut last = 0;
    let mut table = Vec::new();
    for (k, maps) in pairs {
        let range = ranges[*k].clone();
        let remapped = maps.remap(&base_plain[range.clone()]);
        base_plain[range].copy_from_slice(&remapped);
        table.clear();
        maps.write(&mut table);
        write_varint(out, (k - last) as u64);
        out.push(maps.kind());
        write_varint(out, table.len() as u64);
        out.extend_from_slice(&table);
        last = k + 1;
    }
}

/// A container delta of `new` against `base`, if `new` holds deflate streams worth
/// expanding (PNG images' only if `png`): the delta, its modelled decoding time (nanoseconds as
/// [`crate::delta_work`]: the inner delta's and the layer's own, [`DECODE_WORK`]; the start not
/// included), and whether it expands PNG images. `budget`: level 2's plain delta, its size and
/// modelled decoding time, against which containers that cannot pay are not coded.
///
/// At level 2 the base streams the new data holds byte for byte are left compressed
/// ([`skipped`]) where the level's rule says the decoding time that saves is worth the bytes of
/// their ranges ([`skips_pay`]); else the delta is coded again without them. Level 3 skips them
/// always, without weighing and so without a second coding ([`skipped`] decides before the inner
/// coding; research `NDT_L3SKIP=0`: not at level 3).
pub(crate) fn encode(base: &[u8], new: &[u8], options: Options, png: bool, budget: Option<(usize, u64)>) -> Result<(Vec<u8>, u64, bool), bool> {
    let _phase = crate::phases::enter("container", crate::phases::key(&[], &[u64::from(png)]));
    let level = options.tuned().level;
    let skips = (level == 2 && budget.is_some() || level == 3 && crate::tune::get("L3SKIP", 1) == 1) && crate::tune::get("SKIPS", 1) != 0;
    let failed = |e| match e {
        Failed::Png(png) => png,
        Failed::Retry => false,
    };
    match encode_with(base, new, options, (png, skips), budget) {
        Err(Failed::Retry) => encode_with(base, new, options, (png, false), budget).map_err(failed),
        done => done.map_err(failed),
    }
}

/// Why [`encode_with`] gave no delta: as [`encode`]'s error (whether it expands PNG images),
/// or the skipped streams did not pay (code again without them).
enum Failed {
    Png(bool),
    Retry,
}

/// [`encode`], with skipped base streams if `skips`.
fn encode_with(base: &[u8], new: &[u8], options: Options, (png, skips): (bool, bool), budget: Option<(usize, u64)>) -> Result<(Vec<u8>, u64, bool), Failed> {
    let _phase = crate::phases::enter("pass", crate::phases::key(&[], &[u64::from(png), u64::from(skips)]));
    // Rebuilding an xz stream means compressing it again at the xz tools' slow presets: at
    // level 6, and below only where asked (`Options::xz_high`), as the zstd tool's high levels.
    let xz = cfg!(feature = "xz") && options.xz && Options::layer(options.switch(crate::SW_XZ_HIGH), options.tuned().level >= Options::MAX_LEVEL);
    // zstd frames as well (the tool's high levels only where asked: `zstd_params`).
    let zstd = cfg!(feature = "zstd") && options.zstd;
    let big = options.big_streams;
    let threads = options.thread_count();
    let (mut found, mut base_streams, mut scan) = crate::phases::during("scan", crate::phases::key(&[], &[u64::from(png), u64::from(xz), u64::from(zstd)]), || scan_both(base, new, Scan { xz, pdf: true, png, zlib: false, correct: false, follow: false, zstd, big, skips: false }, threads));
    if found.is_empty() {
        return Err(Failed::Png(false));
    }
    // Streams the base holds byte for byte are left as they are.
    let mut by_len: BTreeMap<usize, Vec<&[u8]>> = BTreeMap::new();
    for s in &base_streams {
        by_len.entry(s.len).or_default().push(&base[s.start..s.start + s.len]);
    }
    let changed: Vec<usize> = (0..found.len())
        .filter(|&k| {
            let s = &found[k];
            !by_len.get(&s.len).is_some_and(|same| same.contains(&&new[s.start..s.start + s.len]))
        })
        .collect();
    let (skips, skipped_work) = if skips { crate::phases::during("skips", 0, || skipped((base, &mut base_streams), (new, &found), &changed, scan)) } else { (Vec::new(), 0) };
    scan.skips = !skips.is_empty();
    let budget = budget.filter(|_| options.tuned().level == 2);
    let Ok((changed, least)) = crate::phases::during("probes", crate::phases::key(&[], &[changed.len() as u64, changed.first().map_or(0, |&k| found[k].start as u64)]), || weigh_early(budget, (base, &base_streams), (new, &found, changed), options)) else { return Err(Failed::Png(scan.png)) };
    #[cfg(feature = "knobs")]
    let residual: usize = changed.iter().map(|&k| found[k].len).sum();
    let analysed = parallel_map(&changed, threads, |&k| analyse(&found[k], (base, &base_streams), new, (options, budget), threads));
    let mut body = Vec::with_capacity(new.len());
    let mut corrections = Vec::new();
    let mut manifest = Vec::new();
    let mut raw_from = 0;
    let mut plain_ranges = Vec::new();
    let mut new_names = Vec::new();
    let mut works = Vec::new();
    for (&k, these) in changed.iter().zip(analysed) {
        let Some((kind, these, work)) = these else { continue };
        works.push(work);
        scan.zlib |= matches!(kind, Kind::Zlib | Kind::ZlibPng | Kind::ZlibFollowed);
        scan.correct |= kind.corrected();
        scan.follow |= matches!(kind, Kind::Followed | Kind::FollowedPng);
        let s = &mut found[k];
        s.kind = kind;
        new_names.push(s.name.clone());
        body.extend_from_slice(&new[raw_from..s.start]);
        let at = body.len();
        append_plain(&mut body, core::mem::take(&mut s.plain), usize::MAX);
        plain_ranges.push(at..body.len());
        manifest.push((s.start - raw_from, s.kind, body.len() - at, these.len()));
        #[cfg(feature = "knobs")]
        research::print_piece(s.start);
        corrections.extend_from_slice(&these);
        raw_from = s.start + s.len;
    }
    drop(found);
    if manifest.is_empty() {
        return Err(Failed::Png(false));
    }
    body.extend_from_slice(&new[raw_from..]);
    body.extend_from_slice(&corrections);
    // The decoder's bound: corrections pay against a stream's delta, not its length.
    if body.len() > limits(scan).1.saturating_add(new.len()) { return Err(Failed::Png(false)); }
    let base_names: Vec<Option<core::ops::Range<usize>>> =
        base_streams.iter().map(|s| s.name.clone()).collect();
    let layer = layer_work(base_streams.iter().map(|s| s.len).sum(), new.len(), &works) + layer_kernel_work(&base_streams, &plain_ranges);
    let (mut base_plain, ranges) = expanded(base, &mut base_streams);
    drop(base_streams);
    let pairs = {
        let base_plains: Vec<&[u8]> = ranges.iter().map(|r| &base_plain[r.clone()]).collect();
        let plains: Vec<&[u8]> = plain_ranges.iter().map(|r| &body[r.clone()]).collect();
        let base_names: Vec<Option<&[u8]>> = base_names
            .iter()
            .map(|r| r.clone().map(|r| &base[r]))
            .collect();
        let names: Vec<Option<&[u8]>> = new_names
            .iter()
            .map(|r| r.clone().map(|r| &new[r]))
            .collect();
        if options.jvm_maps() { jvm_pairs((&base_plains, &base_names), (&plains, &names), threads) } else { Vec::new() }
    };
    let mut out = Vec::new();
    write_remaps(&mut out, &pairs, &mut base_plain, &ranges);
    if least.zip(budget).is_some_and(|(least, budget)| cannot_pay(least, layer, budget, new.len())) {
        return Err(Failed::Png(scan.png));
    }
    // The cap on the inner coding's decoding time counts the layer's work on both sides: also the
    // work the skipped streams would have taken, so that it is the decode skipping replaces that
    // anchors the cap (hist r60; research `NDT_SKIPCAP=0`: the layer's own). Without it a layer made
    // cheap by skipping refused approximate copies over a zip's headers that were within the cap
    // before (a slide deck's delta came to 1,108 bytes instead of 582).
    let options = options.containers(false).outer_work((layer + skipped_work * u64::from(crate::tune::get("SKIPCAP", 1) == 1)) * 9 / 2000).expanded_from(base.len() + new.len());
    let inner = crate::phases::during("inner", crate::phases::key(&[&base_plain, &body], &[]), || crate::encode_mut(&mut base_plain, &mut body, options));
    #[cfg(feature = "research")]
    if crate::sync::env("NDREBUILD") {
        eprintln!("rebuild: base {} delta {} layer {layer}", base_plain.len(), inner.len());
    }
    let time = layer / 1000 + crate::delta_work(&inner, base_plain.len(), body.len());
    write_header(&mut out, new.len(), &manifest, scan, &skips);
    #[cfg(feature = "knobs")]
    research::print_residual((png, scan.skips), (residual, changed.len()), (out.len(), inner.len()));
    out.extend_from_slice(&inner);
    if let Some((_, plain_time)) = budget.filter(|_| scan.skips)
        && !skips_pay((out.len(), ranges_len(new.len(), &manifest, scan, &skips)), (crate::decode_time(time), plain_time), skipped_work)
    {
        return Err(Failed::Retry);
    }
    Ok((out, time, scan.png))
}

/// The base streams whose DEX and class files filter 5 remaps, with their maps: DEX files'
/// first, then class files' not taken already.
fn jvm_pairs(base: (&[&[u8]], &[Option<&[u8]>]), new: (&[&[u8]], &[Option<&[u8]>]), threads: usize) -> Vec<(usize, Maps)> {
    let mut pairs: Vec<(usize, Maps)> = dex_pairs(base.0, new.0, threads)
        .into_iter()
        .map(|(k, maps)| (k, Maps::Dex(maps)))
        .collect();
    let taken: alloc::collections::BTreeSet<usize> = pairs.iter().map(|p| p.0).collect();
    pairs.extend(class_pairs(base, new, threads).into_iter().filter(|p| !taken.contains(&p.0)));
    // Each base stream once (class pairs are deduplicated and skip those taken).
    let order = crate::order_by_key(pairs.len(), |j| pairs[j].0 as u64);
    crate::in_order(pairs, &order)
}

/// The bytes the skip list `skips` adds to a container delta's header (its flag too).
fn ranges_len(new_len: usize, manifest: &[Expanded], scan: Scan, skips: &[u8]) -> usize {
    let (mut with, mut without) = (Vec::new(), Vec::new());
    write_header(&mut with, new_len, manifest, scan, skips);
    write_header(&mut without, new_len, manifest, Scan { skips: false, ..scan }, &[]);
    with.len().saturating_sub(without.len())
}

/// Whether a container delta of `len` bytes, `ranges` of them its skipped streams' ranges,
/// decoding in `time` (nanoseconds, [`crate::decode_time`]), beats the same without them as level
/// 2 weighs size and decoding time against the plain delta's (`plain_time`;
/// [`crate::rebuild_charge`]): that one `ranges` bytes smaller, decoding `saved` (thousandths of
/// a nanosecond: inflating the skipped streams and their expanded memory) more slowly. The bytes
/// the other one might gain as copy sources are not guessed. Research: `NDT_SKIPPAY=0` takes them
/// wherever found, `NDT_SKIPPRINT=1` prints each.
fn skips_pay((len, ranges): (usize, usize), (time, plain_time): (u64, u64), saved: u64) -> bool {
    let other = len.saturating_sub(ranges);
    let with = len + crate::rebuild_charge(len, time.saturating_sub(plain_time), plain_time);
    let without = other + crate::rebuild_charge(other, (time + saved / 1000).saturating_sub(plain_time), plain_time);
    #[cfg(feature = "knobs")]
    if crate::tune::get("SKIPPRINT", 0) == 1 {
        std::eprintln!("SKIPPAY len {len} ranges {ranges} time {time} saved {saved} plain {plain_time}: {with} against {without}");
    }
    with < without || crate::tune::get("SKIPPAY", 1) == 0
}

/// Base streams the new data holds byte for byte, taken out of `base_streams` (but those the
/// new data's other streams take as their counterparts), named in a skip list ([`skip_list`])
/// so that the decoder's scan does not try them and does not inflate them. Unchanged entries of a zip are copied from the base's compressed bytes; their plain
/// texts were inflated only as a source of rare copies (a jar's decode spent 62% of its
/// instructions inflating the base). Only where the scan's plain text budget never ran short:
/// then with less of it taken, the decoder's scan finds the same streams at every other place.
/// Returns the list (empty: none skipped) and the decoding work (thousandths of a nanosecond)
/// skipping saves: inflating the skipped streams and their expanded memory ([`PACKED_WORK`],
/// [`KERNEL_BASE_PLAIN_WORK`]).
fn skipped((base, base_streams): (&[u8], &mut Vec<Stream>), (new, found): (&[u8], &[Stream]), changed: &[usize], scan: Scan) -> (Vec<u8>, u64) {
    let (stream_max, max_plain) = limits(scan);
    let widest = if scan.xz || scan.zstd { stream_max.max(MAX_XZ_PLAIN) } else { stream_max };
    let total = base_streams.iter().fold(0usize, |n, s| n.saturating_add(s.plain.len()));
    if total.saturating_add(widest) > max_plain {
        return (Vec::new(), 0);
    }
    let mut by_len: BTreeMap<usize, Vec<&[u8]>> = BTreeMap::new();
    for s in found {
        by_len.entry(s.len).or_default().push(&new[s.start..s.start + s.len]);
    }
    let partners: alloc::collections::BTreeSet<usize> =
        changed.iter().filter_map(|&k| counterpart(&found[k], new, base_streams, base)).collect();
    let skip: Vec<bool> = base_streams
        .iter()
        .enumerate()
        .map(|(k, b)| !partners.contains(&k) && by_len.get(&b.len).is_some_and(|same| same.contains(&&base[b.start..b.start + b.len])))
        .collect();
    let list = skip_list(base, scan, base_streams, &skip);
    let work = base_streams
        .iter()
        .zip(&skip)
        .filter(|s| *s.1)
        .map(|(b, _)| PACKED_WORK * b.len as u64 + KERNEL_BASE_PLAIN_WORK * b.plain.len() as u64)
        .sum();
    let mut k = 0;
    base_streams.retain(|_| {
        k += 1;
        !skip[k - 1]
    });
    (list, work)
}

/// The layer's own decoding work (thousandths of a nanosecond, [`DECODE_WORK`]) for base streams
/// of `packed` bytes, `new_len` bytes of new data and streams rebuilt in `works` (their modelled
/// times). Its inner delta's codings are capped with it (a jar's lost its approximate
/// copies at 4.1x the modelled cycles of the coding without them, 1.14x for the whole decode:
/// 5,059 bytes came to 7,998).
fn layer_work(packed: usize, new_len: usize, works: &[u64]) -> u64 {
    DECODE_WORK + PACKED_WORK * packed as u64 + OUT_WORK * new_len as u64 + works.iter().sum::<u64>()
}

/// The kernel's share of the layer's decoding work (thousandths of a nanosecond, as
/// [`layer_work`]): the fresh memory of the base's streams expanded and of the new ones' plain
/// text (at `plains` in the body), and a decode's own. Fitted to the kernel cycles of 1,040
/// one-thread decodes of the 261 container tuning pairs at levels 2 and 3 with and without the
/// layer, with lib round 17's cost per output byte and a start of each decode that the model
/// leaves out (the process's, about 2 M cycles, which library decodes do not pay): out of fold,
/// container decodes' kernel time predicted 0.86x of measured (median), was 0.06x.
fn layer_kernel_work(base_streams: &[Stream], plains: &[core::ops::Range<usize>]) -> u64 {
    let base_plain: usize = base_streams.iter().map(|s| s.plain.len()).sum();
    let new_plain: usize = plains.iter().map(core::ops::Range::len).sum();
    KERNEL_LAYER_WORK + KERNEL_BASE_PLAIN_WORK * base_plain as u64 + KERNEL_NEW_PLAIN_WORK * new_plain as u64
}

/// See [`layer_kernel_work`]: 1.88 M cycles, 1.15 a base plain byte, 0.54 a new one (at 4.5 a
/// nanosecond).
const KERNEL_LAYER_WORK: u64 = 418_539_556;
const KERNEL_BASE_PLAIN_WORK: u64 = 255;
const KERNEL_NEW_PLAIN_WORK: u64 = 121;

/// Whether level 2 charges PNG image stream `s` in `new` its compressed size or more for its
/// rebuild ([`crate::rebuild_charge`], its likely time, [`likely_rebuild_time`]) on a delta of
/// the plain one's size (`budget`): then it cannot pay even if its delta came to nothing, and is
/// not expanded (a 382 KB PNG of 5.6 MB pixels took the corrections predictor 8.4 s, and then
/// lost; 1 of 98 tuning PNG images pays even at level 3). Other streams are weighed with the
/// container ([`cannot_pay`]): text ones make container deltas far smaller than the plain one,
/// so charged as if of its size, jars and APKs lost every stream at price 1, a tar.gz its
/// 6,259x smaller delta, a zstd frame its 1 KB one.
fn png_cannot_pay(s: &Stream, new: &[u8], budget: Option<(usize, u64)>) -> bool {
    let raw = &new[s.start..s.start + s.len];
    s.kind.png() && budget.is_some_and(|(len, plain_time)| crate::rebuild_charge(len, likely_rebuild_time(s, raw) / 1000, plain_time) >= raw.len())
}

/// Where level 2 weighs a container against its plain delta (`budget`): the changed streams
/// but PNG images that cannot pay ([`png_cannot_pay`]), and the container's least size (the
/// larger of [`least_inner`] and [`residual`]); `Err` where none are left or it cannot pay with its least decoding
/// time before its streams are analysed ([`least_layer_work`]), so that they are not.
fn weigh_early(budget: Option<(usize, u64)>, base: (&[u8], &[Stream]), (new, found, changed): (&[u8], &[Stream], Vec<usize>), options: Options) -> Result<(Vec<usize>, Option<usize>), ()> {
    let Some(budget) = budget else { return Ok((changed, None)) };
    // Streams no setting can rebuild here (zstd frames of the tool's high levels below level 6)
    // are not expanded: they are left out before their level 1 deltas are made.
    let changed: Vec<usize> = changed
        .into_iter()
        .filter(|&k| {
            let s = &found[k];
            !png_cannot_pay(s, new, Some(budget)) && (s.kind != Kind::Zstd || zstd_levels(&new[s.start..s.start + s.len], options.zstd_high).is_some())
        })
        .collect();
    if changed.is_empty() {
        return Err(());
    }
    let least = least_inner(base, (new, found, &changed), options).max(residual(budget.0, found, &changed));
    if cannot_pay(least, least_layer_work((base.1, found, &changed), new.len()), budget, new.len()) {
        return Err(());
    }
    Ok((changed, Some(least)))
}

/// Level 2's bound from below on a container delta from the plain one (`plain` bytes), before
/// the streams are analysed: expanding the `changed` streams of `found` replaces only their
/// compressed bytes by their plain text; every other byte of the new data is the same in the
/// inner delta as in the plain one, and the expanded base holds the raw base too, so the
/// container can save at most what the plain delta spends on those streams, at most about their
/// compressed length (sent as they are). Checked on every coded pass of the 228 guarded container
/// tuning pairs with one (350 passes): none below it, the least 0.7% of the plain delta above
/// (hist round 45). Research (`NDT_RESIDUAL=0`): not used.
fn residual(plain: usize, found: &[Stream], changed: &[usize]) -> usize {
    if crate::tune::get("RESIDUAL", 1) == 0 {
        return 0;
    }
    plain.saturating_sub(changed.iter().map(|&k| found[k].len).sum())
}

/// Level 2's bound from below on a container's inner delta, before its streams are analysed:
/// level 1's deltas of the changed streams (`changed` of `found`) against their counterparts in
/// the base, of which no level 2 inner delta was under 0.178 (288 container pairs, level 1's
/// delta of all the expanded data; `INNER_FLOOR_PERCENT`). Stream by stream, so that nothing
/// is copied (a whole expanded copy took an arXiv paper's PDF from 0.96 GB to 1.5 GB), and
/// large streams by a sample ([`LEAST_SAMPLE`]). Made once
/// for both of [`cannot_pay`]'s checks.
fn least_inner((base, base_streams): (&[u8], &[Stream]), (new, found, changed): (&[u8], &[Stream], &[usize]), options: Options) -> usize {
    let quick = Options { level: 1, ..options.containers(false) };
    let deltas: usize = changed
        .iter()
        .map(|&k| {
            let s = &found[k];
            let other = nearest(s, new, base_streams, base).map_or(&[][..], |k| &base_streams[k].plain[..]);
            // Larger streams by their first `LEAST_SAMPLE` bytes, scaled to their length.
            let (from, to) = (&other[..other.len().min(LEAST_SAMPLE)], &s.plain[..s.plain.len().min(LEAST_SAMPLE)]);
            let delta = crate::encode_one(from, to, quick).len();
            usize::try_from(delta as u128 * s.plain.len() as u128 / to.len().max(1) as u128).unwrap_or(usize::MAX)
        })
        .sum();
    deltas * INNER_FLOOR_PERCENT / 100
}

/// The most of a stream's plain text (and of its counterpart's) [`least_inner`] codes: the
/// memory of a 16 MiB level 1 delta, where a tar.gz's 161 MB stream took its level 2 encode
/// from 1.0 GB to 1.7 GB.
const LEAST_SAMPLE: usize = 16 << 20;

/// The base stream [`least_inner`] codes new stream `s` against: the zip entry of the same
/// name, else the stream of the same kind (PNG or not, any method) whose plain text is closest
/// in length.
fn nearest(s: &Stream, new: &[u8], base_streams: &[Stream], base: &[u8]) -> Option<usize> {
    let named = s.name.as_ref().and_then(|name| {
        let name = &new[name.clone()];
        base_streams.iter().position(|b| b.name.as_ref().is_some_and(|n| &base[n.clone()] == name))
    });
    named.or_else(|| {
        (0..base_streams.len())
            .filter(|&k| base_streams[k].kind.png() == s.kind.png())
            .min_by_key(|&k| base_streams[k].plain.len().abs_diff(s.plain.len()))
    })
}

/// The least of the layer's decoding work (thousandths of a nanosecond, [`layer_work`] and
/// [`layer_kernel_work`]) before the streams are analysed: each changed stream rebuilt at the
/// least a stream and the least a byte any rebuild costs ([`rebuild_time`]).
fn least_layer_work((base_streams, found, changed): (&[Stream], &[Stream], &[usize]), new_len: usize) -> u64 {
    let rebuilt: Vec<u64> = changed.iter().map(|&k| LEAST_PIECE_WORK + LEAST_BYTE_WORK * found[k].plain.len() as u64).collect();
    let plains: Vec<core::ops::Range<usize>> = changed.iter().map(|&k| 0..found[k].plain.len()).collect();
    layer_work(base_streams.iter().map(|s| s.len).sum(), new_len, &rebuilt) + layer_kernel_work(base_streams, &plains)
}

/// The least of [`rebuild_time`]'s costs a stream and a plain byte, over every way to rebuild.
const LEAST_PIECE_WORK: u64 = min_of(&[PIECE_WORK, ZLIB_PIECE_WORK[0], ZLIB_PIECE_WORK[1], FOLLOW_PIECE_WORK[0], FOLLOW_PIECE_WORK[1]]);
const LEAST_BYTE_WORK: u64 = min_of(&[ZLIB_BYTE_WORK, FOLLOW_BYTE_WORK, CORRECTED_WORK, ZLIB_WORK[0], ZLIB_WORK[1], ZSTD_WORK[0], ZSTD_WORK[1], FOLLOW_WORK[0], FOLLOW_WORK[1]]);

const fn min_of(values: &[u64]) -> u64 {
    let (mut least, mut k) = (u64::MAX, 0);
    while k < values.len() {
        if values[k] < least {
            least = values[k];
        }
        k += 1;
    }
    least
}

/// Whether level 2 would refuse a container whose inner delta is `least` bytes at least and whose
/// layer takes `layer` at least to decode, against `budget` (the plain delta and its decoding
/// time): where its size and its charge for decoding more slowly ([`crate::rebuild_charge`])
/// already reach the plain delta, it is not analysed (`layer` the least before) or not coded.
/// Research (`NDT_BEYOND=0`): weighed only once coded (the 261 container tuning pairs: no delta
/// changes, PDFs' encode 2.3x).
fn cannot_pay(least: usize, layer: u64, (budget, plain_time): (usize, u64), new_len: usize) -> bool {
    if crate::tune::get("BEYOND", 1) == 0 {
        return false;
    }
    // Its inner delta decodes in about the plain one's time: the layer's is the difference.
    let floor = least + crate::rebuild_charge(least, layer / 1000, plain_time);
    floor >= budget && floor.saturating_mul(crate::CONTAINER_SURE) > new_len
}

/// What rebuilds new stream `s` from its plain text (as [`corrections`]), if it is worth
/// expanding: large corrections can cost more than they save, and then the stream stays
/// compressed (looked at early, from an estimate, and again).
fn analyse(s: &Stream, (base, base_streams): (&[u8], &[Stream]), new: &[u8], (options, budget): (Options, Option<(usize, u64)>), threads: usize) -> Option<(Kind, Vec<u8>, u64)> {
    let (raw, other) = (&new[s.start..s.start + s.len], counterpart(s, new, base_streams, base));
    let _phase = crate::phases::enter("analyse", crate::phases::key(&[raw], &[s.start as u64]));
    // A PNG image's rebuild is charged again with its time once known ([`png_cannot_pay`]).
    let budget = budget.filter(|_| options.tuned().level == 2 && s.kind.png());
    let charged = |time: u64| budget.is_some_and(|(len, plain_time)| crate::rebuild_charge(len, time / 1000, plain_time) >= raw.len());
    let sizes = core::cell::OnceCell::new();
    // Corrections only where the receiver can apply them (`Options::corrections`).
    let pays = |corrections: usize| {
        options.corrections_ok()
            && (corrections * DOUBTFUL_SHARE <= raw.len() || {
                let (plain, compressed) = *sizes.get_or_init(|| expansion_sizes(options, base, other.map(|k| &base_streams[k]), s, raw));
                plain + corrections < compressed
            })
    };
    let slow = options.zstd_high;
    let follow = match options.tuned().level {
        2..=4 => Follow::Any,
        _ => Follow::Exact,
    };
    let (kind, data, time) = corrections(s, raw, other.map(|k| (k, base, &base_streams[k])), (threads, slow, follow, &charged, options.lim()), &pays)?;
    (!charged(time) && (!kind.corrected() || pays(data.len()))).then_some((kind, data, time))
}

/// Where a stream zlib wrote is rebuilt following its base stream's tokens: levels 2 to 4,
/// whose decoding comes first, take it whatever the exceptions cost; levels 5 and 6, whose
/// size does, where it needs none.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    Any,
    Exact,
}

/// Streams whose corrections are at least `1 / DOUBTFUL_SHARE` of their compressed bytes are
/// expanded only where they pay ([`expansion_sizes`]).
const DOUBTFUL_SHARE: usize = 20;

/// The base stream most like new stream `s` (its index): the zip entry of the same name, else
/// the base's stream of the same kind (PNG or not) whose plain text is closest in length.
fn counterpart(s: &Stream, new: &[u8], base_streams: &[Stream], base: &[u8]) -> Option<usize> {
    if let Some(name) = &s.name {
        let name = &new[name.clone()];
        if let Some(k) = base_streams.iter().position(|b| b.name.as_ref().is_some_and(|n| &base[n.clone()] == name)) {
            return Some(k);
        }
    }
    (0..base_streams.len())
        .filter(|&k| base_streams[k].kind.png() == s.kind.png() && !base_streams[k].kind.other_method())
        .min_by_key(|&k| base_streams[k].plain.len().abs_diff(s.plain.len()))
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
fn expansion_sizes(options: Options, base: &[u8], other: Option<&Stream>, s: &Stream, raw: &[u8]) -> (usize, usize) {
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
fn corrections(s: &Stream, compressed: &[u8], other: Option<(usize, &[u8], &Stream)>, (threads, slow, follow, charged, limits): (usize, bool, Follow, &dyn Fn(u64) -> bool, &crate::Limits), pays: &dyn Fn(usize) -> bool) -> Option<(Kind, Vec<u8>, u64)> {
    // The base stream is guessed from if it is a deflate stream of the same kind.
    let other = other.filter(|o| !o.2.kind.other_method() && o.2.kind.png() == s.kind.png());
    let source = other.map(|(k, base, b)| (k, base, b.start, b.len, b.kind.png(), b.plain.as_slice()));
    // Its modelled time, deflating as zlib's settings say where it does.
    let timed = |(kind, data, deflating): (Kind, Vec<u8>, Deflating)| {
        let time = rebuild_time(kind, deflating, s.plain.len(), data.len());
        #[cfg(feature = "knobs")]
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
                    let mut out = Vec::with_capacity(data.len() + 4);
                    write_varint(&mut out, base as u64);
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
    #[cfg(feature = "knobs")]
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
        #[cfg(feature = "knobs")]
        research::set_deflated(followed.deflated);
        #[cfg(feature = "knobs")]
        let pays = pays || crate::tune::get("FOLLOWRULE", 0) == 2;
        if pays && (follow != Follow::Exact || followed.exceptions.is_empty()) {
            let deflating = (settings.level, Some(followed.steps));
            // And be faster than deflating all of it, by the decode's model ([`rebuild_time`]),
            // the full rebuild trying as many steps a byte as following did where it deflated.
            let full_steps = u64::try_from(u128::from(followed.steps) * plain.len() as u128 / followed.deflated.max(1) as u128).unwrap_or(u64::MAX);
            let faster = followed.deflated == 0
                || rebuild_time(Kind::ZlibFollowed, deflating, plain.len(), data.len()) < rebuild_time(Kind::Zlib, (settings.level, Some(full_steps)), plain.len(), 2);
            #[cfg(feature = "knobs")]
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
        if zlib_rebuild(plain, Recipe { settings, chunks: None }, (usize::MAX, threads)).as_deref() == Some(deflate) {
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
    let mut zlib = Vec::with_capacity(deflate.len() + 6);
    zlib.extend_from_slice(header);
    zlib.extend_from_slice(&deflate);
    drop(deflate);
    zlib.extend_from_slice(&adler32(plain).to_be_bytes());
    idat_frame(&zlib, &sizes)
}

/// Where one of the base's streams is (start, length, whether a PNG's, length of its plain
/// text), and its plain text in the expanded base if that is the stream's own (not remapped).
type Place<'a> = ((usize, usize, bool, usize), Option<&'a [u8]>);

/// The [`Place`]s of the base's streams at `places`, their plain texts at `ranges` of
/// `base_plain` (where it still holds them), the streams `remaps` names remapped.
fn own_places<'p>(places: &[(usize, usize, bool, usize)], ranges: &[core::ops::Range<usize>], base_plain: &'p [u8], remaps: &[RemapTable<'_>]) -> Vec<Place<'p>> {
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
fn followed_plains(
    mut base_plain: Vec<u8>,
    ranges: Vec<core::ops::Range<usize>>,
    followed: &[usize],
    remaps: &[RemapTable<'_>],
) -> (Vec<u8>, Vec<core::ops::Range<usize>>) {
    let mut kept: Vec<usize> = followed.iter().copied().filter(|&k| k < ranges.len() && remaps.iter().all(|r| r.0 != k)).collect();
    crate::sort_indices(&mut kept);
    kept.dedup();
    if kept.iter().map(|&k| ranges[k].len()).sum::<usize>() > base_plain.len() / 2 {
        return (base_plain, ranges);
    }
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

/// The base stream a stream of kind `kind` follows, by its rebuilding bytes `these`.
fn followed_stream(kind: Kind, these: &[u8]) -> Option<usize> {
    if !matches!(kind, Kind::Followed | Kind::FollowedPng | Kind::ZlibFollowed) {
        return None;
    }
    usize::try_from(read_varint_at(these, &mut 0).ok()?).ok()
}

/// A deflate stream of kind `kind` rebuilt from its plain text and `these` bytes (in up to
/// `max_out` output bytes), with the base and where its streams are for those that guess from
/// one (`places` has a [`Place`] for each); a followed stream's tables taken inside `tables`.
fn rebuild_stream(
    kind: Kind,
    plain: &[u8],
    these: &[u8],
    (max_out, threads): (usize, usize),
    (base, places): (&[u8], &[Place<'_>]),
    tables: &crate::sync::Hold<'_>,
) -> Result<Vec<u8>, Error> {
    #[cfg(feature = "knobs")]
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
        return source.and_then(|source| zlib_following(plain, these, source, (max_out, threads))).ok_or(Error::Corrupt);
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
fn zlib_following(plain: &[u8], these: &[u8], (base_plain, tokens): (alloc::borrow::Cow<'_, [u8]>, Vec<u32>), (max_out, threads): (usize, usize)) -> Option<Vec<u8>> {
    let settings = ndelta_deflate::zlib::Settings::from_bytes(*these.first_chunk::<2>()?)?;
    let mut pos = 2;
    let count = usize::try_from(read_varint_at(these, &mut pos).ok()?).ok()?;
    // Each exception takes a byte at least.
    if count > these.len() {
        return None;
    }
    let mut exceptions = Vec::with_capacity(count);
    let mut at = 0u32;
    for _ in 0..count {
        let gap = u32::try_from(read_varint_at(these, &mut pos).ok()?).ok()?;
        at = at.checked_add(gap)?;
        exceptions.push(at);
    }
    if pos != these.len() {
        return None;
    }
    let following = ndelta_deflate::zlib::Following::new(&base_plain, tokens)?;
    #[cfg(feature = "knobs")]
    {
        count_deflate("zf", settings.level, plain.len());
        // The bytes deflated (the rest takes the base's tokens): following again, counted apart.
        if crate::tune::get("DSTAT", 0) == 1 {
            let followed = ndelta_deflate::zlib::follow_tokens(plain, settings, &following, None, &exceptions, |n, f| crate::parallel(n, threads, f))?;
            count_deflate("zfd", settings.level, followed.deflated);
            count_deflate("zfs", settings.level, usize::try_from(followed.steps).unwrap_or(usize::MAX));
        }
    }
    let width = crate::tune::get("FOLLOW_WIDTH", 2) * threads;
    ndelta_deflate::zlib::deflate_following(plain, settings, (&following, &exceptions), (width, threads == 1, max_out), |n, f| crate::parallel(n, threads, f))
}

/// The stream zlib writes for `plain` as `recipe` says, on `threads` threads: the pieces of a
/// stream written in pieces, or a large one cut into pieces ([`ndelta_deflate::zlib::deflate_parallel`]);
/// on one thread `None` once past `max_out` bytes.
fn zlib_rebuild(plain: &[u8], recipe: Recipe, (max_out, threads): (usize, usize)) -> Option<Vec<u8>> {
    #[cfg(feature = "knobs")]
    count_deflate("zl", recipe.settings.level, plain.len());
    #[cfg(feature = "knobs")]
    if crate::tune::get("DSTAT", 0) == 1 {
        let steps = ndelta_deflate::zlib::chain_steps(plain, recipe.settings);
        count_deflate("zls", recipe.settings.level, usize::try_from(steps).unwrap_or(usize::MAX));
    }
    if recipe.chunks.is_some() && threads > 1 {
        return Some(ndelta_deflate::zlib::deflate_recipe_with(plain, recipe, |n, f| crate::parallel(n, threads, f)));
    }
    if recipe.chunks.is_some() || threads < 2 || plain.len() < PARALLEL_DEFLATE {
        return ndelta_deflate::zlib::deflate_recipe_bounded(plain, recipe, max_out);
    }
    // Four pieces a thread: pieces deflate at different speeds, and the last to finish
    // decided (a 1.7 GB tar: 10.6 -> 10.2 s with one a thread).
    let piece = plain.len().div_ceil(threads * crate::tune::get("DEFLATE_PIECES", 4)).max(PARALLEL_DEFLATE / 2);
    Some(ndelta_deflate::zlib::deflate_parallel(plain, recipe.settings, piece, |n, f| crate::parallel(n, threads, f)))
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
fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    crate::parallel(items.len(), threads, |i| f(&items[i]))
}

fn read_usize(data: &[u8], pos: &mut usize) -> Result<usize, Error> {
    let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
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
fn read_scan(delta: &[u8]) -> Result<(Scan, usize), Error> {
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

fn read_varint_at(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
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
    let mut pairs = Vec::new();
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
    let mut manifest = Vec::new();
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
    let (mut base_plain, ranges) = expanded(base, &mut base_streams);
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
    // The same bound as the scan's (`Scan::big` raises it).
    let (_, max_plain) = limits(scan);
    // With streams expanded into it, the inner delta's base is one this layer made: what layers
    // inside find in it (the call-site layer's tables) is charged, not in `E`. Without, it is
    // this layer's own base, copied unchanged.
    let keep = hold.keeper().base_kept(places.is_empty());
    let body = crate::decode_one_mut(&mut base_plain, body, keep.lim(max_plain.saturating_add(new_len)))?;
    let corrections_len = manifest
        .iter()
        .try_fold(0usize, |sum, &(_, _, _, c)| sum.checked_add(c))
        .ok_or(Error::Corrupt)?;
    let split = body
        .len()
        .checked_sub(corrections_len)
        .ok_or(Error::Corrupt)?;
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
        pieces.push((raw, kind, plain, these));
    }
    #[cfg(feature = "knobs")]
    count_decode((base.len(), new_len), &places, (&ranges, remaps), &pieces);
    if pieces.iter().any(|p| reserved(p.1, &body[p.3.clone()], new_len)) {
        return Err(Error::UnsupportedVersion);
    }
    let followed: Vec<usize> = pieces.iter().filter_map(|p| followed_stream(p.1, &body[p.3.clone()])).collect();
    let (base_plain, ranges) = followed_plains(base_plain, ranges, &followed, remaps);
    let base_places = if followed.is_empty() { Vec::new() } else { own_places(&places, &ranges, &base_plain, remaps) };
    // What the body does not hold, the raw parts and the PNG chunks' framing (12 bytes a chunk),
    // fits in the declared length before any stream is rebuilt (review 2, finding 2: a piece of
    // 2^60 empty chunks asked for that much, and many pieces for the output limit each).
    let (raw_len, least) = pieces
        .iter()
        .try_fold((split - at, split - at), |(raw, sum), p| {
            let raw = raw.checked_add(p.0.len())?;
            let sum = sum.checked_add(p.0.len())?.checked_add(png_framing(p.1, &body[p.3.clone()], new_len))?;
            Some((raw, sum))
        })
        .ok_or(Error::Corrupt)?;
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
    let total = pieces.iter().zip(&streams).try_fold(split - at, |sum, ((raw, ..), stream)| {
        sum.checked_add(raw.len())?.checked_add(stream.len())
    });
    if total != Some(new_len) {
        return Err(Error::Corrupt);
    }
    Ok(assemble(body, &pieces, &streams, at..split, new_len))
}

/// libzstd releases a zstd piece may name ([`ZSTD_VERSIONS`]).
const ZSTD_RELEASES: u8 = 2;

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
fn reserved(kind: Kind, these: &[u8], new_len: usize) -> bool {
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
    #[cfg(feature = "knobs")]
    let start = std::time::Instant::now();
    let out = match kind {
        Kind::Xz => XzParams::read(these).ok().and_then(|p| xz_deflate(plain, p, threads, (xz_memory, new_len))).ok_or(Error::Corrupt),
        Kind::Zstd => zstd_deflate(plain, these, (threads, new_len)).ok_or(Error::Corrupt),
        _ => rebuild_stream(kind, plain, these, (new_len, threads), (base, places), tables),
    };
    #[cfg(feature = "knobs")]
    time_piece(kind, plain, these, start);
    out
}

/// The tables rebuilding a piece of `kind` (`plain_len` bytes of plain text, its own bytes
/// `these`) takes beyond each thread's fixed state, as their size is the delta's choice: an xz or
/// zstd compressor's at its level, the corrections' tokens, a base stream's tokens as it is
/// inflated where it is followed ([`followed_memory`] after that), the listed exceptions or
/// chunk sizes.
#[inline(never)]
fn piece_memory(kind: Kind, (plain_len, left): (usize, usize), these: &[u8], places: &[Place<'_>]) -> usize {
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
fn follow_memory((_, len, png, size): (usize, usize, bool, usize), own: bool) -> usize {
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
fn followed_memory(kind: Kind, (plain, tokens): &(alloc::borrow::Cow<'_, [u8]>, Vec<u32>), (plain_len, left): (usize, usize), these: &[u8]) -> usize {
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
#[cfg(feature = "knobs")]
fn time_piece(kind: Kind, plain: &[u8], these: &[u8], start: std::time::Instant) {
    let ns = start.elapsed().as_nanos();
    research::PIECES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(alloc::format!("{kind:?} {} {} {ns}", plain.len(), these.len()));
}

/// Research (`NDT_DSTAT`): plain bytes deflated again by zlib's method at `level`, as `how`
/// (`zl` from the settings alone, `zf` following a base stream's tokens, `zfd` of those the
/// bytes deflated), or the match candidates deflating tried (`zls`, `zfs`).
#[cfg(feature = "knobs")]
fn count_deflate(how: &str, level: u8, plain: usize) {
    const LEVELS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    crate::tune::work::add(how, &[(LEVELS[usize::from(level.min(9))], plain as u64)]);
}

/// Research (`NDT_DSTAT`): a container decode's own work: the base's streams inflated (where
/// they are and their plain text), the new data's rebuilt, by kind, and the base's DEX and class
/// files renumbered.
#[cfg(feature = "knobs")]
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
fn assemble(mut body: Vec<u8>, pieces: &[Piece], streams: &[Vec<u8>], tail: core::ops::Range<usize>, new_len: usize) -> Vec<u8> {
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
    let mut out = Vec::with_capacity(new_len);
    for ((raw, ..), stream) in pieces.iter().zip(streams) {
        out.extend_from_slice(&body[raw.clone()]);
        out.extend_from_slice(stream);
    }
    out.extend_from_slice(&body[tail]);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use crate::prelude::*;
    use miniz_oxide::deflate::compress_to_vec;

    /// The new data written over the body keeps no more memory than its room (A9 audit E-1:
    /// the body's capacity, every stream's plain text, stayed with a history's versions).
    #[test]
    fn assembled_in_place_keeps_only_its_room() {
        let plain = 1usize << 20;
        let mut body = vec![7u8; 3];
        body.resize(3 + plain, 0);
        let pieces = [(0..3, super::Kind::Deflate, 3..3 + plain, 0..0)];
        let streams = [vec![1u8; 10]];
        let out = super::assemble(body, &pieces, &streams, 3 + plain..3 + plain, 13);
        assert_eq!(out, [7, 7, 7, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
        assert!(out.capacity() <= crate::sync::room(13), "capacity {}", out.capacity());
    }

    fn text(seed: u32, len: usize) -> Vec<u8> {
        let words = [
            "delta", "base", "stream", "copy", "field", "record", "page", "word",
        ];
        let mut state = seed;
        let mut out = Vec::new();
        while out.len() < len {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            out.extend_from_slice(words[(state >> 16) as usize % words.len()].as_bytes());
            out.push(if state.is_multiple_of(7) { b'\n' } else { b' ' });
        }
        out
    }

    #[cfg(feature = "corrections")]
    fn gzip(plain: &[u8], level: u8) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&compress_to_vec(plain, level));
        out.extend_from_slice(&[0; 8]);
        out
    }

    fn zip_entry_with(name: &[u8], plain: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        out
    }

    fn zip_entry(name: &[u8], plain: &[u8]) -> Vec<u8> {
        zip_entry_with(name, plain, &compress_to_vec(plain, 6))
    }

    fn zip_entry_zlib(name: &[u8], plain: &[u8]) -> Vec<u8> {
        zip_entry_with(name, plain, &ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()))
    }

    /// A gzip member of `plain` deflated as zlib does with `settings`.
    fn gzip_with(plain: &[u8], settings: ndelta_deflate::zlib::Settings) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, settings));
        out.extend_from_slice(&[0; 8]);
        out
    }

    /// The kind of the first stream in a container delta's manifest.
    fn first_kind(delta: &[u8]) -> u8 {
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let mut pos = 1;
        for _ in 0..4 {
            super::read_varint_at(delta, &mut pos).unwrap();
        }
        delta[pos]
    }

    // A stream zlib wrote, much like the base's: rebuilt following the base stream's tokens at
    // levels 2 to 4 (kind 10), by its settings alone at level 5 unless it needs no exceptions.
    #[test]
    fn control_bytes_found_anywhere() {
        assert!(!super::has_control_bytes(b""));
        // With escapes and without: blocks of 256 bytes are tested by their bytes or at once.
        for chars in [&b"text\t\r\n\x0c\x1b\xc3\xa9"[..], b"text\t\r\n\x0c\xc3\xa9"] {
            let text: Vec<u8> = (0..600).map(|k| chars[k % chars.len()]).collect();
            assert!(!super::has_control_bytes(&text));
            for b in 0..=255u8 {
                for at in [0, 7, 63, 64, 130, 255, 256, 300, 511, 512, 599] {
                    let mut data = text.clone();
                    data[at] = b;
                    let control = b < 0x20 && !matches!(b, 0x09..=0x0d | 0x1b);
                    assert_eq!(super::has_control_bytes(&data), control, "{b} at {at}");
                }
            }
        }
    }

    #[test]
    fn zlib_streams_follow_the_base() {
        use ndelta_deflate::zlib::{Settings, Tool};
        let old = text(3, 3_000_000);
        let mut new = old.clone();
        for k in 0..40 {
            let at = 1000 + k * 70_000;
            new.splice(at..at, b"inserted words here".iter().copied());
            new[at + 30_000] = b'#';
        }
        for tool in [Tool::Zlib, Tool::Chromium] {
            let settings = Settings { level: 9, tool, ..Settings::default() };
            let (base, target) = (gzip_with(&old, settings), gzip_with(&new, settings));
            // Level 2 weighs the container by its decoding time first (level 9's following
            // decodes ~250x as slowly as the plain delta here), from level 1's inner delta, which
            // on this made-up text is ~20x level 2's: it may keep the plain delta.
            let two = crate::encode_one(&base, &target, crate::Options::level(2));
            assert!(two[0] != super::CONTAINER_SCAN_BYTE || first_kind(&two) == 10, "{tool:?} level 2");
            assert_eq!(crate::decode(&base, &two).unwrap(), target, "{tool:?} level 2");
            for level in [3u8, 5] {
                let delta = crate::encode_one(&base, &target, crate::Options::level(level));
                let kind = first_kind(&delta);
                assert!(if level < 5 { kind == 10 } else { matches!(kind, 3 | 10) }, "{tool:?} level {level}: kind {kind}");
                assert_eq!(crate::decode(&base, &delta).unwrap(), target, "{tool:?} level {level}");
            }
        }
    }

    // An explicit switch wins over the level: containers at level 1, none at level 3; xz streams
    // at level 3 with `xz_high`.
    #[cfg(feature = "corrections")]
    #[test]
    fn container_switches_win_over_the_level() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let expanded = |options: crate::Options| {
            let delta = crate::encode_one(&base, &target, options);
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            delta[0] == super::CONTAINER_SCAN_BYTE
        };
        assert!(!expanded(crate::Options::level(1)));
        assert!(expanded(crate::Options::level(1).containers(true)));
        assert!(expanded(crate::Options::level(3)));
        assert!(!expanded(crate::Options::level(3).containers(false)));
        #[cfg(feature = "xz")]
        {
            use super::{XzParams, xz_deflate};
            let params = XzParams { preset: 3, check: 1, block_size: 0 };
            let (base, target) = (xz_deflate(&old, params, 1, (usize::MAX, usize::MAX)).unwrap(), xz_deflate(&new, params, 1, (usize::MAX, usize::MAX)).unwrap());
            let xz = |options: crate::Options| {
                let delta = crate::encode_one(&base, &target, options);
                assert_eq!(crate::decode(&base, &delta).unwrap(), target);
                delta[0] == super::CONTAINER_SCAN_BYTE && crate::read_varint(&delta[1..]).unwrap().0 & super::Scan::XZ != 0
            };
            assert!(!xz(crate::Options::level(3)));
            assert!(xz(crate::Options::level(3).xz_high(true)));
            assert!(!xz(crate::Options::level(6).xz_high(false)));
        }
    }

    // With no stream analysed past zlib's settings read from it
    // (`Limits::deflate_analysis_max`), a stream miniz_oxide made stays compressed.
    #[cfg(feature = "corrections")]
    #[test]
    fn deflate_analysis_follows_its_limit() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let delta = |limits: crate::Limits| crate::encode_one(&base, &target, crate::Options::default().limits(limits));
        let (analysed, direct) = (delta(crate::Limits::new()), delta(crate::Limits::new().deflate_analysis_max(Some(0))));
        assert!(analysed.len() * 20 < direct.len(), "{} vs {}", analysed.len(), direct.len());
        assert_eq!(crate::decode(&base, &direct).unwrap(), target);
        // `Options::corrections(false)` leaves non-zlib deflate streams compressed (ENC-10).
        let has_corr = |d: &[u8]| d.first() == Some(&super::CONTAINER_SCAN_BYTE) && crate::read_varint(&d[1..]).unwrap().0 & super::Scan::CORRECT != 0;
        let no_corr = crate::encode_with(&base, &target, crate::Options::level(3).corrections(false));
        assert!(analysed.len() * 20 < no_corr.len(), "{} vs {}", analysed.len(), no_corr.len());
        assert!(has_corr(&analysed));
        assert!(!has_corr(&no_corr));
        assert_eq!(crate::decode(&base, &no_corr).unwrap(), target);
        // `Limits::corrections_full_max` reaches the corrections trial path and still round-trips.
        for cap in [Some(0), Some(1 << 20), None] {
            let capped = delta(crate::Limits::new().corrections_full_max(cap));
            assert!(has_corr(&capped));
            assert_eq!(crate::decode(&base, &capped).unwrap(), target);
        }
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn gzip_contents_are_delta_coded() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        new[150_000] = b'#';
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let delta = crate::encode(&base, &target);
        let plain = crate::encode_one(&base, &target, crate::Options::default().containers(false));
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert!(matches!(delta[1], 16 | 48), "{}", delta[1]);
        assert!(
            delta.len() * 20 < plain.len(),
            "{} vs {}",
            delta.len(),
            plain.len()
        );
        assert_eq!(crate::decode(&base, &delta).unwrap(), target);
        assert_eq!(
            crate::decoded_len(base.len(), &delta).unwrap(),
            target.len()
        );
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn streams_found_ahead_are_those_found_in_order() {
        use super::{BaseStreams, Scan, Stream, streams};
        // Zip entries, gzip members between some, and a signature with no stream after it.
        let parts: Vec<Vec<u8>> = (0..12).map(|k| text(k, 9_000 + 700 * k as usize)).collect();
        let mut data = Vec::new();
        for (k, p) in parts.iter().enumerate() {
            data.extend_from_slice(&zip_entry(format!("{k}.txt").as_bytes(), p));
            if k % 4 == 1 {
                data.extend_from_slice(b"PK\x03\x04 not an entry");
                data.extend_from_slice(&gzip(p, 1 + k as u8 % 9));
            }
        }
        let scan = Scan { pdf: true, ..Scan::default() };
        let key = |s: &Stream| (s.start, s.len, s.plain.clone(), s.kind as u8, s.name.clone(), s.pdf);
        let serial: Vec<_> = streams(&data, scan, 1, None, &[]).iter().map(key).collect();
        assert_eq!(serial.len(), 15);
        for threads in [2, 5] {
            assert_eq!(streams(&data, scan, threads, None, &[]).iter().map(key).collect::<Vec<_>>(), serial);
        }
        let base_streams = streams(&data, scan, 1, None, &[]);
        let known = BaseStreams::new(&data, &base_streams);
        let found = streams(&data, scan, 3, Some(&|data, limit| known.plain(data, limit)), &[]);
        assert_eq!(found.iter().map(key).collect::<Vec<_>>(), serial);
    }

    // The decoder's scan, passing over the ranges the encoder lists, finds exactly the base
    // streams the encoder kept: on one thread and ahead on several.
    #[cfg(feature = "corrections")]
    #[test]
    fn skipped_streams_leave_the_others_found() {
        use super::{Scan, Stream, read_skips, scan_both, skipped, streams};
        let parts: Vec<Vec<u8>> = (0..16).map(|k| text(k, 9_000 + 700 * k as usize)).collect();
        let build = |changed: &[usize]| {
            let mut data = Vec::new();
            for (k, p) in parts.iter().enumerate() {
                let mut p = p.clone();
                if changed.contains(&k) {
                    p[100] ^= 1;
                }
                data.extend_from_slice(&zip_entry(format!("{k}.txt").as_bytes(), &p));
                if k % 5 == 2 {
                    data.extend_from_slice(b"PK\x03\x04 not an entry");
                    data.extend_from_slice(&gzip(&p, 1 + k as u8 % 9));
                }
            }
            data
        };
        let base = build(&[]);
        let new = build(&[3, 4, 9, 15]);
        let key = |s: &Stream| (s.start, s.len, s.plain.clone(), s.kind as u8, s.name.clone(), s.pdf);
        for threads in [1, 3] {
            let (found, mut base_streams, scan) = scan_both(&base, &new, Scan { pdf: true, ..Scan::default() }, threads);
            let all = base_streams.len();
            let changed: Vec<usize> = (0..found.len()).filter(|&k| base_streams.iter().all(|b| base[b.start..b.start + b.len] != new[found[k].start..found[k].start + found[k].len])).collect();
            assert_eq!(changed.len(), 4);
            let (list, ..) = skipped((&base, &mut base_streams), (&new, &found), &changed, scan);
            let skips = read_skips(&list, &mut 0, &base, scan).unwrap();
            // The changed entries' counterparts are kept, the rest skipped in runs between them.
            assert!(skips.len() >= 3 && base_streams.len() < all, "{skips:?} {}", base_streams.len());
            for scan_threads in [1, 3] {
                let again = streams(&base, Scan { skips: true, ..scan }, scan_threads, None, &skips);
                assert_eq!(again.iter().map(key).collect::<Vec<_>>(), base_streams.iter().map(key).collect::<Vec<_>>());
            }
        }
    }

    // Versions 1 and 2 of the container layer (0x10, 0x30) are retired: the encoder writes 0x40
    // with flags, and a delta starting with either old tag is refused as unsupported, never
    // decoded.
    #[test]
    fn retired_container_tags_are_refused() {
        let base = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &text(2, 4_000))].concat();
        let mut changed = text(2, 4_000);
        changed[100] ^= 1;
        let new = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &changed)].concat();
        let delta = crate::encode(&base, &new);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        for tag in [0x10u8, 0x30] {
            let mut old = delta.clone();
            old[0] = tag;
            assert!(matches!(crate::decode(&base, &old), Err(crate::Error::UnsupportedVersion)), "{tag:#x}");
            assert!(crate::decoded_len(base.len(), &old).is_err(), "{tag:#x}");
        }
    }

    /// Manifest kinds and scan flags kept for later versions are refused as an unsupported
    /// version; a kind its scan flag does not allow stays corrupt.
    #[test]
    fn values_kept_for_later_versions_are_unsupported() {
        use super::{Kind, Scan, read_scan, read_usize, reserved};
        let base = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &text(2, 4_000))].concat();
        let mut changed = text(2, 4_000);
        changed[100] ^= 1;
        let new = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &changed)].concat();
        let delta = crate::encode(&base, &new);
        let (scan, mut pos) = read_scan(&delta).unwrap();
        assert!(!scan.zstd);
        for _ in 0..3 {
            read_usize(&delta, &mut pos).unwrap();
        }
        for (kind, error) in [(11, crate::Error::UnsupportedVersion), (255, crate::Error::UnsupportedVersion), (9, crate::Error::Corrupt)] {
            let mut bad = delta.clone();
            bad[pos] = kind;
            assert_eq!(crate::decode(&base, &bad), Err(error), "kind {kind}");
        }
        assert!(matches!(Scan::from_flags(512), Err(crate::Error::UnsupportedVersion)));
        assert!(Scan::from_flags(256).is_ok());
        // A piece's own bytes: libzstd release; corrections version and way (after the base
        // stream followed, and a PNG's one chunk size and zlib header); zlib tool and recipe flag.
        for (case, (kind, these, kept)) in [
            (Kind::Zstd, &[3, 1][..], false),
            (Kind::Zstd, &[3, 2], true),
            (Kind::Corrected, &[1, 0], false),
            (Kind::Corrected, &[3, 0], true),
            (Kind::Followed, &[5, 2, 1], false),
            (Kind::Followed, &[5, 2, 2], true),
            (Kind::CorrectedPng, &[2, 40, 0x78, 0x9c, 1], false),
            (Kind::CorrectedPng, &[2, 40, 0x78, 0x9c, 3], true),
            (Kind::FollowedPng, &[0, 2, 40, 0x78, 0x9c, 2, 2], true),
            (Kind::Zlib, &[6, 7], false),
            (Kind::Zlib, &[6, 14], true),
            (Kind::Zlib, &[6, 7, 1, 0x80, 0x80, 4], false),
            (Kind::Zlib, &[6, 7, 2, 0x80, 0x80, 4], true),
            (Kind::ZlibPng, &[2, 40, 0x78, 0x9c, 6, 15], true),
            (Kind::ZlibFollowed, &[0, 6, 7, 2], false),
            (Kind::ZlibFollowed, &[0, 6, 13], false),
            (Kind::ZlibFollowed, &[0, 6, 14], true),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(reserved(kind, these, 1000), kept, "case {case}: {these:?}");
        }
    }

    // The candidates are the signatures `may_start` accepts, gzip headers with names, comments
    // and extra fields included, at every kind of scan and near the data's end.
    #[test]
    fn candidates_are_where_streams_may_start() {
        use super::{Candidates, Scan, Signatures, may_start};
        let mut data = Vec::new();
        for (k, flags) in [0u8, 4, 8, 16, 24, 28, 2, 0x20, 30].into_iter().enumerate() {
            data.extend_from_slice(&[0x1f, 0x8b, 8, flags, 0, 0, 0, 0, 0, 3]);
            data.extend_from_slice(&[(k * 7) as u8, 0, b'n', b'a', b'm', b'e', 0, b'c', 0, 1, 2, 3, 4, 5]);
        }
        data.extend_from_slice(&zip_entry(b"a.txt", &text(1, 500)));
        data.extend_from_slice(b"PK\x03\x04\x14\x00\x00\x00\x00\x00");
        data.extend_from_slice(b"stream\r\n\x78\x9c..stream\n\x78\x01..stream\n\x00\x00 IDAT\x78\x9c IDAT\x00\x01");
        data.extend_from_slice(super::XZ_MAGIC);
        data.extend_from_slice(super::ZSTD_MAGIC);
        data.extend_from_slice(&[0x1f, 0x8b, 8, 8, 0, 0, 0, 0, 0, 3, b'x']);
        let scans = [Scan::default(), Scan { pdf: true, png: true, xz: true, zstd: true, ..Scan::default() }, Scan { png: true, ..Scan::default() }];
        for scan in scans {
            for cut in [data.len(), data.len() - 3, data.len() - 20, 40, 17] {
                let data = &data[..cut];
                let mut signatures = Signatures::new(data, scan);
                let mut want = Vec::new();
                let mut from = 0;
                while let Some(i) = signatures.at_or_after(from) {
                    if may_start(data, i, scan) {
                        want.push(i);
                    }
                    from = i + 1;
                }
                assert_eq!(Candidates::new(data, scan).collect::<Vec<_>>(), want, "{} {cut}", scan.flags());
            }
        }
    }

    // A base of nothing but gzip signatures with names that never end, and one of NULs between
    // names: the candidates are found in time and memory linear in the base (searched to its end
    // at each, the first would take about 10^12 steps), and a skip list over them reads back.
    #[test]
    fn candidates_of_a_hostile_base() {
        use super::{Candidates, Scan, read_skips};
        let named = [0x1f, 0x8b, 8, 8].repeat(1 << 19);
        assert_eq!(Candidates::new(&named, Scan::default()).count(), 0);
        // Extra fields of 64 KiB, then a name: NULs held for each candidate, at most 64 KiB's.
        let ended = [0x1f, 0x8b, 8, 12, 0, 0, 0, 0, 0, 3, 0xff, 0xff, 0].repeat(1 << 17);
        let want = (0..ended.len()).filter(|&i| ended[i..].starts_with(&[0x1f, 0x8b, 8]) && super::may_start(&ended, i, Scan::default())).count();
        assert!(want > 120_000, "{want}");
        assert_eq!(Candidates::new(&ended, Scan::default()).count(), want);
        // Every other candidate kept and the rest skipped from the 2,000th on (form 0); the first 1,000
        // skipped (form 1).
        let mut list = Vec::new();
        crate::write_varint(&mut list, 1000 << 1);
        list.extend_from_slice(&[1u8; 1000]);
        let ranges = read_skips(&list, &mut 0, &ended, Scan::default()).unwrap();
        assert_eq!(ranges.len(), 1001);
        assert_eq!(ranges.last().unwrap(), &(2000 * 13..ended.len()));
        let ranges = read_skips(&[2 << 1 | 1, 0, 0xe8, 7], &mut 0, &ended, Scan::default()).unwrap();
        assert_eq!(ranges, Vec::from_iter(core::iter::once(0..1000 * 13)));
    }

    // Damaged or hostile skip lists fail cleanly; a list skipping nothing, form 1 without runs or
    // with a run ending at the last candidate, and form 1 no shorter than form 0 are corrupt.
    #[test]
    fn skip_lists_read_back_or_fail() {
        use super::{Scan, read_skips};
        use crate::Error;
        let base = [zip_entry(b"a", &text(1, 300)), zip_entry(b"b", &text(2, 300)), zip_entry(b"c", &text(3, 300))].concat();
        let starts: Vec<usize> = super::Candidates::new(&base, Scan::default()).collect();
        assert_eq!(starts.len(), 3);
        let read = |list: &[u8]| read_skips(list, &mut 0, &base, Scan::default());
        let one = |r: core::ops::Range<usize>| Vec::from_iter(core::iter::once(r));
        // Form 0: none kept (all skipped); the middle one kept; an index past the last.
        assert_eq!(read(&[0]).unwrap(), one(starts[0]..base.len()));
        assert_eq!(read(&[1 << 1, 1]).unwrap(), [starts[0]..starts[1], starts[2]..base.len()]);
        assert_eq!(read(&[1 << 1, 2]).unwrap(), one(starts[0]..starts[2]));
        assert!(matches!(read(&[1 << 1, 3]), Err(Error::Corrupt)));
        assert!(matches!(read(&[2 << 1, 1, 1]), Err(Error::Corrupt)));
        // Form 0: the first kept; the first and the last kept; all kept (skipping nothing).
        assert_eq!(read(&[1 << 1, 0]).unwrap(), one(starts[1]..base.len()));
        assert_eq!(read(&[2 << 1, 0, 1]).unwrap(), one(starts[1]..starts[2]));
        assert!(matches!(read(&[3 << 1, 0, 0, 0]), Err(Error::Corrupt)));
        // Form 1: none (all kept); skipped from the first; runs to the end; past it; a later empty
        // run; kept, skipped, kept.
        assert!(matches!(read(&[1]), Err(Error::Corrupt)));
        assert!(matches!(super::skip_flips(&[1], &mut 0), Err(Error::Corrupt)));
        assert_eq!(read(&[1 << 1 | 1, 0]).unwrap(), one(starts[0]..base.len()));
        assert!(matches!(read(&[2 << 1 | 1, 1, 2]), Err(Error::Corrupt)));
        assert!(matches!(read(&[2 << 1 | 1, 1, 3]), Err(Error::Corrupt)));
        assert!(matches!(read(&[3 << 1 | 1, 1, 0, 1]), Err(Error::Corrupt)));
        assert_eq!(read(&[2 << 1 | 1, 1, 1]).unwrap(), one(starts[1]..starts[2]));
        // A count past the bytes left, and a count beyond any delta, allocate nothing.
        assert!(matches!(read(&[9 << 1, 1, 1]), Err(Error::Truncated)));
        assert!(read(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
        assert!(read(&[1 << 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1]).is_err());
    }

    #[cfg(feature = "corrections")]
    #[test]
    fn zip_entries_changed_and_unchanged() {
        let a = text(2, 50_000);
        let b = text(3, 80_000);
        let mut b2 = b.clone();
        b2[40_000] = b'!';
        let base = [zip_entry(b"a.txt", &a), zip_entry(b"b.txt", &b)].concat();
        let new = [
            zip_entry(b"a.txt", &a),
            zip_entry(b"b.txt", &b2),
            b"tail".to_vec(),
        ]
        .concat();
        let delta = crate::encode(&base, &new);
        // The unchanged entry is left compressed (level 3 skips: scan flag 256).
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert_eq!(crate::read_varint(&delta[1..]).unwrap().0, 16 | 32 | super::Scan::SKIPS);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    // A zip whose other entries did not change: level 2 leaves them compressed (scan flag 256),
    // the decoder passes over them, and a damaged header fails cleanly.
    #[test]
    fn unchanged_entries_stay_compressed() {
        let parts: Vec<Vec<u8>> = (0..12).map(|k| text(20 + k, 30_000)).collect();
        let mut changed = parts[5].clone();
        changed[10_000] = b'!';
        let zip_of = |five: &[u8]| -> Vec<u8> {
            parts.iter().enumerate().flat_map(|(k, p)| zip_entry_zlib(format!("{k}.txt").as_bytes(), if k == 5 { five } else { p })).collect()
        };
        let (base, new) = (zip_of(&parts[5]), zip_of(&changed));
        let delta = crate::encode_with(&base, &new, crate::Options::level(2));
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let (flags, _) = crate::read_varint(&delta[1..]).unwrap();
        assert!(flags & super::Scan::SKIPS != 0, "{flags}");
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        // Level 3 writes them too, without weighing them; level 5 writes none.
        let other = crate::encode_with(&base, &new, crate::Options::level(3));
        assert!(crate::read_varint(&other[1..]).unwrap().0 & super::Scan::SKIPS != 0);
        assert_eq!(crate::decode(&base, &other).unwrap(), new);
        let other = crate::encode_with(&base, &new, crate::Options::level(5));
        assert_eq!(crate::read_varint(&other[1..]).unwrap().0 & super::Scan::SKIPS, 0);
        for i in 1..delta.len().min(48) {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = delta.clone();
                bad[i] ^= flip;
                if let Ok(out) = crate::decode(&base, &bad) {
                    assert_eq!(out.len(), crate::decoded_len(base.len(), &bad).unwrap());
                }
            }
        }
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn damaged_container_deltas_fail_cleanly() {
        let old = text(4, 30_000);
        let mut new = old.clone();
        new[20_000] = b'%';
        let (base, target) = (gzip(&old, 9), gzip(&new, 9));
        let delta = crate::encode(&base, &target);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert!(matches!(delta[1], 16 | 48), "{}", delta[1]);
        for i in 1..delta.len() {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = delta.clone();
                bad[i] ^= flip;
                if let Ok(out) = crate::decode(&base, &bad) {
                    assert_eq!(out.len(), crate::decoded_len(base.len(), &bad).unwrap());
                }
            }
            assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
        }
    }
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_high_frames_are_delta_coded_at_level_6_or_when_asked() {
        let old = text(9, 400_000);
        let mut new = old.clone();
        new.splice(7_000..7_000, b"an inserted line\n".iter().copied());
        new[300_000] = b'@';
        for (level, version) in [(20, ndelta_zstd::Libzstd::V1_5_7), (19, ndelta_zstd::Libzstd::V1_5_6), (16, ndelta_zstd::Libzstd::V1_5_7)] {
            let base = ndelta_zstd::compress_stream(&old, level, version).unwrap();
            let target = ndelta_zstd::compress_stream(&new, level, version).unwrap();
            let delta = crate::encode_one(&base, &target, crate::Options::level(6));
            assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE, "level {level}");
            let asked = crate::encode_one(&base, &target, crate::Options::level(4).zstd_high(true));
            assert_eq!(asked[0], super::CONTAINER_SCAN_BYTE, "level {level}");
            assert_eq!(crate::decode(&base, &asked).unwrap(), target);
            // Level 5 leaves them alone unless asked.
            let five = crate::encode_one(&base, &target, crate::Options::level(5));
            assert!(five.len() > 10 * delta.len(), "level {level}: {}", five.len());
            assert_eq!(crate::decode(&base, &five).unwrap(), target);
            assert!(delta.len() < 1_000, "level {level}: {}", delta.len());
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), target.len());
            // The default level leaves zstd frames alone, as does `Options::zstd(false)`.
            let quick = crate::encode(&base, &target);
            assert_eq!(crate::decode(&base, &quick).unwrap(), target);
            assert!(quick.len() > 10 * delta.len());
            let without = crate::encode_one(&base, &target, crate::Options::level(5).zstd(false));
            assert!(!matches!(without[0], super::CONTAINER_SCAN_BYTE));
            assert_eq!(crate::decode(&base, &without).unwrap(), target);
            for i in (1..delta.len()).step_by(11) {
                let mut bad = delta.clone();
                bad[i] ^= 0x5a;
                let _ = crate::decode(&base, &bad);
                assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
            }
        }
        // The tool's default level rebuilds fast: expanded from level 2 (both releases).
        for version in [ndelta_zstd::Libzstd::V1_5_7, ndelta_zstd::Libzstd::V1_5_6] {
            let base = ndelta_zstd::compress_stream(&old, 3, version).unwrap();
            let target = ndelta_zstd::compress_stream(&new, 3, version).unwrap();
            for level in [2, 3] {
                let delta = crate::encode_one(&base, &target, crate::Options::level(level));
                assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE, "level {level} {version:?}");
                assert!(delta.len() < 1_000, "level {level}: {}", delta.len());
                assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            }
        }
        // A frame the zstd tool did not write stays as it is.
        let other = ndelta_zstd::compress_stream(&old, 18, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        let mut odd = other.clone();
        odd[4] = 0x00;
        let delta = crate::encode_one(&other, &odd, crate::Options::level(5));
        assert_eq!(crate::decode(&other, &delta).unwrap(), odd);
    }

    #[cfg(feature = "xz")]
    #[test]
    fn xz_contents_are_delta_coded_at_level_6_or_from_level_4_when_asked() {
        use super::{XzParams, xz_deflate};
        let old = text(7, 300_000);
        let mut new = old.clone();
        new.splice(5_000..5_000, b"an inserted line\n".iter().copied());
        new[200_000] = b'@';
        for params in [
            XzParams {
                preset: 0x86,
                check: 4,
                block_size: 0,
            },
            XzParams {
                preset: 3,
                check: 1,
                block_size: 64 << 10,
            },
        ] {
            let base = xz_deflate(&old, params, 2, (crate::limits::XZ_MEMORY, usize::MAX)).unwrap();
            let target = xz_deflate(&new, params, 2, (crate::limits::XZ_MEMORY, usize::MAX)).unwrap();
            let delta = crate::encode_one(&base, &target, crate::Options::level(4).xz_high(true));
            let xz = |d: &[u8]| d[0] == super::CONTAINER_SCAN_BYTE && crate::read_varint(&d[1..]).unwrap().0 & super::Scan::XZ != 0;
            assert!(xz(&delta), "{params:?}");
            assert!(xz(&crate::encode_one(&base, &target, crate::Options::level(5).xz_high(true))), "{params:?}");
            let six = crate::encode_one(&base, &target, crate::Options::level(6));
            assert!(xz(&six), "{params:?}");
            assert_eq!(crate::decode(&base, &six).unwrap(), target);
            // Levels 4 and 5 leave them alone unless asked (the stream unexpanded: a delta of
            // the compressed bytes, many times larger).
            for level in [4, 5] {
                let plain = crate::encode_one(&base, &target, crate::Options::level(level));
                assert!(!xz(&plain), "level {level} {params:?}");
                assert!(plain.len() > 5 * delta.len(), "level {level} {params:?}: {}", plain.len());
                assert_eq!(crate::decode(&base, &plain).unwrap(), target);
            }
            assert!(delta.len() < 2_000, "{params:?}: {}", delta.len());
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            assert_eq!(
                crate::decoded_len(base.len(), &delta).unwrap(),
                target.len()
            );
            // The default level leaves xz streams alone.
            let quick = crate::encode(&base, &target);
            assert!(!xz(&quick));
            assert_eq!(crate::decode(&base, &quick).unwrap(), target);
            // So does `Options::xz(false)`, for receivers without the `xz` feature.
            let without = crate::encode_one(&base, &target, crate::Options::level(5).xz_high(true).xz(false));
            assert_ne!(without[0], super::CONTAINER_SCAN_BYTE);
            assert_eq!(crate::decode(&base, &without).unwrap(), target);
            for i in (1..delta.len()).step_by(7) {
                let mut bad = delta.clone();
                bad[i] ^= 0x5a;
                let _ = crate::decode(&base, &bad);
                assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
            }
        }
    }
    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn pdf_streams_are_delta_coded() {
        let pdf = |pages: &[Vec<u8>]| {
            let mut out = b"%PDF-1.5\n".to_vec();
            for (k, page) in pages.iter().enumerate() {
                let data = miniz_oxide::deflate::compress_to_vec_zlib(page, 6);
                out.extend_from_slice(
                    format!(
                        "{k} 0 obj << /Length {} /Filter /FlateDecode >>\nstream\r\n",
                        data.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&data);
                out.extend_from_slice(b"\r\nendstream\nendobj\n");
            }
            out.extend_from_slice(b"%%EOF\n");
            out
        };
        let pages: Vec<Vec<u8>> = (0..4).map(|k| text(20 + k, 40_000)).collect();
        let mut changed = pages.clone();
        changed[2].splice(500..500, b"a new sentence ".iter().copied());
        let (base, new) = (pdf(&pages), pdf(&changed));
        let delta = crate::encode(&base, &new);
        // The unchanged pages' streams are left compressed (level 3 skips: scan flag 256).
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert_eq!(crate::read_varint(&delta[1..]).unwrap().0, 2 | 16 | super::Scan::SKIPS);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
        let plain = crate::encode_one(&base, &new, crate::Options::default().containers(false));
        assert!(
            delta.len() * 5 < plain.len(),
            "{} vs {}",
            delta.len(),
            plain.len()
        );
        for i in (1..delta.len()).step_by(3) {
            let mut bad = delta.clone();
            bad[i] ^= 0x24;
            let _ = crate::decode(&base, &bad);
        }
    }

    /// A PNG of `rows` (each a filter byte and its pixels) with IDAT chunks of `chunk` bytes.
    fn png(rows: &[u8], chunk: usize) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut put = |kind: &[u8], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&super::crc32(&[kind, data]).to_be_bytes());
        };
        put(b"IHDR", &[0, 0, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0]);
        for part in miniz_oxide::deflate::compress_to_vec_zlib(rows, 6).chunks(chunk) {
            put(b"IDAT", part);
        }
        put(b"IEND", &[]);
        out
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn png_image_data_is_delta_coded_through_its_chunks() {
        let rows = text(31, 120_000);
        let mut changed = rows.clone();
        changed[60_000..60_040].copy_from_slice(&[7; 40]);
        let (base, new) = (png(&rows, 8192), png(&changed, 8192));
        let delta = crate::encode(&base, &new);
        assert_eq!(&delta[..2], &[super::CONTAINER_SCAN_BYTE, 4 | 16 | 32]);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        let plain = crate::encode_one(&base, &new, crate::Options::default().containers(false));
        assert!(delta.len() * 5 < plain.len(), "{} vs {}", delta.len(), plain.len());
        for i in (1..delta.len()).step_by(3) {
            let mut bad = delta.clone();
            bad[i] ^= 0x24;
            let _ = crate::decode(&base, &bad);
        }
    }

    #[test]
    fn png_with_a_wrong_crc_keeps_its_chunks() {
        let rows = text(32, 60_000);
        let mut changed = rows.clone();
        changed[30_000] ^= 1;
        let base = png(&rows, 4096);
        let mut new = png(&changed, 4096);
        let at = ndelta_memmem::find(&new, b"IDAT").unwrap() + 4 + 4096;
        new[at] ^= 0xff;
        let delta = crate::encode(&base, &new);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    #[test]
    fn idat_sizes_roundtrip() {
        for sizes in [vec![5], vec![8192, 8192, 100], vec![10, 20, 30], vec![7, 7], vec![125; 71]] {
            let mut out = Vec::new();
            super::write_idat_sizes(&mut out, &sizes);
            let mut pos = 0;
            let read = super::read_idat_sizes(&out, &mut pos, 100).unwrap();
            assert_eq!(read.iter().collect::<Vec<_>>(), sizes);
            assert_eq!((read.count(), read.total()), (sizes.len(), Some(sizes.iter().sum())));
            assert_eq!(pos, out.len());
        }
    }

    #[cfg(feature = "std")]
    static IDAT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The PNG chunk reads of `run` scanning `data` (see `IDAT_WATCH`).
    #[cfg(feature = "std")]
    fn steps_on(data: &[u8], run: &dyn Fn(&[u8])) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        super::IDAT_WATCH.store(data.as_ptr() as usize, Relaxed);
        super::IDAT_STEPS.store(0, Relaxed);
        run(data);
        let steps = super::IDAT_STEPS.load(Relaxed);
        super::IDAT_WATCH.store(0, Relaxed);
        steps
    }

    /// Consecutive 0-byte `IDAT` chunks must scan in linear time in both `Candidates` and
    /// `streams` (and during `decode_with` with a skip-list delta), whether or not their CRC
    /// starts with a valid zlib header.
    #[cfg(feature = "std")]
    #[test]
    fn zero_byte_idat_chunks_scan_linearly() {
        type Runner<'a> = (&'static str, &'a dyn Fn(&[u8]));
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan::from_flags(super::Scan::PNG | super::Scan::SKIPS).unwrap();
        // Minimal skip-list container delta (`flags = PNG | SKIPS`, `new_len = 16`, 1 entry,
        // skip list keeping candidate 0 only: `form 0, count 1, idx 0` = `[0x02, 0x00]`,
        // truncated inner delta). Reaches `Candidates` before failing.
        let skip_delta = [super::CONTAINER_SCAN_BYTE, 0x84, 0x02, 16, 1, 0, 1, 0, 0, 0x02, 0x00, 0x50];
        for chunk in [b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00", b"\x00\x00\x00\x00IDAT\x78\x9c\x00\x00"] {
            let small: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 256).collect();
            let large: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 2048).collect();
            let runs: [Runner<'_>; 3] = [
                ("candidates", &|d| { let _ = super::Candidates::new(d, scan).count(); }),
                ("streams", &|d| { let _ = super::streams(d, scan, 1, None, &[]); }),
                ("decode_with", &|d| { let _ = crate::decode_with(d, &skip_delta, crate::DecodeOptions::new().max_output(64)); }),
            ];
            for (name, measure) in runs {
                let s_small = steps_on(&small, measure);
                let s_large = steps_on(&large, measure);
                assert!(s_small > 0 && s_small <= 3 * 256, "{name}: small steps = {s_small}");
                // 8x input size: linear is 8x, O(N^2) would be ~64x.
                assert!(s_large <= 10 * s_small, "{name}: steps grew superlinearly ({s_small} -> {s_large})");
            }
        }
    }

    /// Consecutive `>= 2`-byte `IDAT` chunks starting with a valid zlib header (`78 9c`) must
    /// scan in linear time in `streams` (single- and multi-threaded) and `decode_with`, without
    /// changing `Candidates` positions or streams found on valid PNGs (even 2-byte-chunked PNGs or
    /// a bogus `IDAT` right before a real PNG's `IDAT`s).
    #[cfg(feature = "std")]
    #[test]
    fn two_byte_zlib_idat_chunks_scan_linearly() {
        type Runner<'a> = (&'static str, &'a dyn Fn(&[u8]));
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan::from_flags(super::Scan::PNG).unwrap();
        // Minimal 9-byte `flags = PNG | zlib` container delta with truncated inner delta (reaches
        // `streams(base)` in `decode_body` before failing).
        let delta = [super::CONTAINER_SCAN_BYTE, 12, 64, 1, 0, 3, 0, 0, 0x50];
        let cases: &[(&str, &[u8])] = &[
            ("2B_78_9c_stored_bad_nlen", b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00"),
            ("3B_78_9c_btype3", b"\x00\x00\x00\x03IDAT\x78\x9c\x06\x00\x00\x00\x00"),
            ("3B_78_9c_fixed_corrupt", b"\x00\x00\x00\x03IDAT\x78\x9c\x02\x00\x00\x00\x00"),
            ("3B_78_9c_fixed_literals", b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00"),
            ("4B_78_9c_fixed_early_end", b"\x00\x00\x00\x04IDAT\x78\x9c\x03\x00\x00\x00\x00\x00"),
            ("7B_78_9c_stored_len_65535", b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00"),
        ];
        for &(label, chunk) in cases {
            let small: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 256).collect();
            let large: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 2048).collect();
            assert_eq!(super::Candidates::new(&small, scan).count(), 256, "{label}");
            assert_eq!(super::Candidates::new(&large, scan).count(), 2048, "{label}");
            let runs: [Runner<'_>; 2] = [
                ("streams", &|d| { assert!(super::streams(d, scan, 1, None, &[]).is_empty()); }),
                ("decode_with", &|d| { let _ = crate::decode_with(d, &delta, crate::DecodeOptions::new().max_output(64)); }),
            ];
            for (name, measure) in runs {
                let s_small = steps_on(&small, measure);
                let s_large = steps_on(&large, measure);
                assert!(s_small > 0, "{label}/{name}: zero steps");
                // 8x input size: linear is ~8x, O(N^2) would be ~64x.
                assert!(s_large <= 10 * s_small, "{label}/{name}: steps grew superlinearly ({s_small} -> {s_large})");
            }
        }
        // Truncated chain tail: failed run is also cached so every chunk in the chain is walked once.
        {
            let chunk = b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00";
            let trunc_tail = b"\x00\x01\x00\x00IDAT\x78\x9c";
            let make = |k| {
                let mut v: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * k).collect();
                v.extend_from_slice(trunc_tail);
                v
            };
            let s_small = steps_on(&make(256), &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&make(2048), &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "truncated chain grew superlinearly ({s_small} -> {s_large})");
        }
        // Parallel `found_ahead` (>= 64 KiB, threads = 4) shares `IdatRun` and stays linear.
        {
            let chunk = b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00";
            let par: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 4096).collect();
            assert!(par.len() >= super::PARALLEL_SCAN);
            let steps = steps_on(&par, &|d| assert!(super::streams(d, scan, 4, None, &[]).is_empty()));
            // At most 4 threads racing once + O(1) lookup per chunk (~4 * 4096 + 4096 << 4096^2 / 2).
            assert!(steps <= 12 * 4096, "parallel IDAT scan steps = {steps}");
        }
        // Identity on valid PNGs: a PNG split into 2-byte IDAT chunks, and a bogus 2-byte IDAT
        // immediately followed by a real PNG's IDATs, still yield the exact same streams.
        let plain = text(61, 4_000);
        let raw = ndelta_deflate::zlib::deflate(&plain, ndelta_deflate::zlib::Settings::default());
        let zlib = [&[0x78u8, 0x9c][..], &raw[..], &super::adler32(&plain).to_be_bytes()[..]].concat();
        let mut two_byte_png = Vec::new();
        for part in zlib.chunks(2) {
            two_byte_png.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
            two_byte_png.extend_from_slice(b"IDAT");
            two_byte_png.extend_from_slice(part);
            two_byte_png.extend_from_slice(&super::crc32(&[b"IDAT", part]).to_be_bytes());
        }
        let found = super::streams(&two_byte_png, scan, 1, None, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].plain, plain);
        let bogus = b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00";
        let glued = [&bogus[..], &two_byte_png[..]].concat();
        let found_glued = super::streams(&glued, scan, 1, None, &[]);
        assert_eq!(found_glued.len(), 1);
        assert_eq!(found_glued[0].start, bogus.len());
        assert_eq!(found_glued[0].plain, plain);
    }

    /// B-5 adversarial layouts: truncated IDAT prefix (`5a`), nested IDATs inside an outer IDAT
    /// (`5b`), converging nested IDATs sharing a long 0-byte IDAT tail, and parallel `found_ahead`
    /// with nested IDATs must all execute strictly linearly (`steps <= c * data.len()`).
    #[cfg(feature = "std")]
    #[test]
    fn idat_table_linear_on_adversarial_layouts() {
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan { png: true, ..super::Scan::default() };
        let chunk_2b = b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00";
        let chunk_3b = b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00";

        // 5a: truncated IDAT prefix followed by K 2-byte / 3-byte IDAT chunks.
        for &(label, chunk) in &[("5a_2b", &chunk_2b[..]), ("5a_3b", &chunk_3b[..])] {
            let make = |k| {
                let mut v = b"\x01\x00\x00\x00IDAT\x78\x9c\x00\x00\x00\x00".to_vec();
                for _ in 0..k {
                    v.extend_from_slice(chunk);
                }
                v
            };
            let small = make(256);
            let large = make(2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "{label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "{label}: steps {s_large} > 2 * len {}", large.len());
        }

        // 5b: outer IDAT chunk wrapping K inner IDAT chunks (serial + parallel >= 64 KiB).
        for &(label, chunk) in &[("5b_2b", &chunk_2b[..]), ("5b_3b", &chunk_3b[..])] {
            let make = |k| {
                let mut inner = vec![0x78, 0x9c, 0x07, 0x00];
                for _ in 0..k {
                    inner.extend_from_slice(chunk);
                }
                let mut v = Vec::new();
                v.extend_from_slice(&u32::try_from(inner.len()).unwrap().to_be_bytes());
                v.extend_from_slice(b"IDAT");
                v.extend_from_slice(&inner);
                v.extend_from_slice(&[0; 4]);
                v
            };
            let small = make(256);
            let large = make(2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "{label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "{label}: steps {s_large} > 2 * len {}", large.len());
            // Parallel `found_ahead` (>= 64 KiB, threads = 4) with nested outer IDAT + trailing chain.
            let mut par = make(4600);
            for _ in 0..512 {
                par.extend_from_slice(chunk);
            }
            assert!(par.len() >= super::PARALLEL_SCAN);
            let s_par = steps_on(&par, &|d| assert!(super::streams(d, scan, 4, None, &[]).is_empty()));
            assert!(s_par <= 2 * par.len(), "{label}_par: steps {s_par} > 2 * len {}", par.len());
        }

        // Converging nested IDATs: K nested outer candidates all ending at the exact same offset T,
        // where T starts a chain of M IDAT chunks (both 0-byte and non-empty, including >= 64 KiB
        // on threads 1, 2, 4, 8 so `found_ahead` runs).
        for (label, tail) in [("empty_tail", &b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00"[..]), ("nonempty_tail", &b"\x00\x00\x00\x02IDAT\x00\x00\x00\x00\x00\x00"[..])] {
            let make = |k: usize, m: usize| {
                let stride = 12usize;
                let tail_at = k * stride + 8;
                let mut v = vec![0u8; tail_at];
                for j in 0..k {
                    let at = j * stride;
                    let len = tail_at - (at + 12);
                    v[at..at + 4].copy_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
                    v[at + 4..at + 8].copy_from_slice(b"IDAT");
                    v[at + 8] = 0x78;
                    v[at + 9] = 0x9c;
                }
                for _ in 0..m {
                    v.extend_from_slice(tail);
                }
                v
            };
            let small = make(64, 256);
            let large = make(512, 2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "converging {label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "converging {label}: steps {s_large} > 2 * len {}", large.len());
            let par = make(2_000, 4_000);
            assert!(par.len() >= super::PARALLEL_SCAN);
            for threads in [1, 2, 4, 8] {
                let s_par = steps_on(&par, &|d| assert!(super::streams(d, scan, threads, None, &[]).is_empty()));
                assert!(s_par <= 2 * par.len(), "converging {label} threads={threads}: steps {s_par} > 2 * len {}", par.len());
            }
        }
    }

    /// Straightforward reference implementation of the `FORMAT.md` PNG IDAT scan rule (no caching,
    /// no precomputed table): differential oracle for [`super::streams`] and [`super::Candidates`].
    #[cfg(feature = "std")]
    #[allow(clippy::too_many_lines)]
    #[test]
    fn idat_table_matches_format_md_reference() {
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ref_png_at = |data: &[u8], i: usize, limit: usize| -> Option<(usize, usize, Vec<u8>)> {
            let mut at = i.checked_sub(4)?;
            let first_len = usize::try_from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)).ok()?;
            if first_len < 2 || !data.get(i + 4..i + 6).is_some_and(|h| super::zlib_header(h[0], h[1])) {
                return None;
            }
            let mut joined = Vec::new();
            while data.get(at + 4..at + 8) == Some(b"IDAT") {
                let len = usize::try_from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)).ok()?;
                let next = (at + 8).checked_add(len)?.checked_add(4).filter(|&e| e <= data.len())?;
                joined.extend_from_slice(&data[at + 8..at + 8 + len]);
                at = next;
            }
            if joined.len() < 6 + super::MIN_STREAM || !super::zlib_header(joined[0], joined[1]) {
                return None;
            }
            let (used, plain) = super::inflate(&joined[2..], limit, None, &mut false)?;
            (used + 6 == joined.len()).then_some((i - 4, at, plain))
        };
        let ref_streams = |data: &[u8]| -> Vec<(usize, usize, Vec<u8>)> {
            let (stream_max, max_plain) = super::limits(super::Scan { png: true, ..super::Scan::default() });
            let mut out = Vec::new();
            let mut total = 0usize;
            let mut i = 0usize;
            while i < data.len() && total < max_plain {
                if data[i..].starts_with(b"IDAT") {
                    let left = max_plain - total;
                    if let Some((start, end, plain)) = ref_png_at(data, i, stream_max.min(left)) {
                        total += plain.len();
                        out.push((start, end - start, plain));
                        i = end;
                        continue;
                    }
                }
                i += 1;
            }
            out
        };
        let ref_cands = |data: &[u8]| -> Vec<usize> {
            (0..data.len())
                .filter(|&i| {
                    data[i..].starts_with(b"IDAT")
                        && data.get(i + 4..i + 6).is_some_and(|h| super::zlib_header(h[0], h[1]))
                })
                .collect()
        };

        let scan = super::Scan { png: true, ..super::Scan::default() };
        let check = |label: &str, data: &[u8]| {
            assert_eq!(super::Candidates::new(data, scan).collect::<Vec<_>>(), ref_cands(data), "{label} cands");
            let want = ref_streams(data);
            for threads in [1, 4] {
                let got: Vec<_> = super::streams(data, scan, threads, None, &[])
                    .into_iter()
                    .filter(|s| s.kind == super::Kind::Png)
                    .map(|s| (s.start, s.len, s.plain))
                    .collect();
                assert_eq!(got, want, "{label} streams (threads={threads})");
            }
        };

        // Build a couple of valid multi-chunk zlib streams for embedding in adversarial/random inputs.
        let p1 = text(71, 600);
        let z1 = [&[0x78u8, 0x9c][..], &ndelta_deflate::zlib::deflate(&p1, ndelta_deflate::zlib::Settings::default()), &super::adler32(&p1).to_be_bytes()].concat();
        let p2 = text(72, 1200);
        let z2 = [&[0x78u8, 0x9c][..], &ndelta_deflate::zlib::deflate(&p2, ndelta_deflate::zlib::Settings::default()), &super::adler32(&p2).to_be_bytes()].concat();
        let make_idat = |parts: &[&[u8]]| -> Vec<u8> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
                out.extend_from_slice(b"IDAT");
                out.extend_from_slice(part);
                out.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
            }
            out
        };

        // 1. Valid PNG nested inside a bogus outer IDAT chunk (both single-chunk and multi-chunk).
        let valid_multi = make_idat(&[&z1[..2], b"", b"", &z1[2..10], &z1[10..]]);
        let mut nested_valid = Vec::new();
        let outer_payload = [&[0x78u8, 0x9c, 0x07, 0x00][..], &valid_multi].concat();
        nested_valid.extend_from_slice(&make_idat(&[&outer_payload]));
        check("nested_valid_inside_bad_outer", &nested_valid);

        // 2. Valid PNG nested inside a 2-chunk outer IDAT whose second chunk is valid_multi's tail (converging!).
        let valid_tail = make_idat(&[&z1[10..]]);
        let mut converging_valid = Vec::new();
        let prefix_part = make_idat(&[&z1[..10]]);
        let outer_len = 4 + prefix_part.len();
        converging_valid.extend_from_slice(&u32::try_from(outer_len).unwrap().to_be_bytes());
        converging_valid.extend_from_slice(b"IDAT");
        converging_valid.extend_from_slice(&[0x78, 0x9c, 0x12, 0x00]);
        converging_valid.extend_from_slice(&prefix_part);
        converging_valid.extend_from_slice(&[0; 4]);
        converging_valid.extend_from_slice(&valid_tail);
        check("converging_valid_outer_and_inner", &converging_valid);

        // 3. Truncated prefix + valid multi-chunk PNG + truncated tail after another valid PNG.
        let mut trunc_mix = b"\x01\x00\x00\x00IDAT\x78\x9c\x00\x00\x00\x00".to_vec();
        trunc_mix.extend_from_slice(&valid_multi);
        trunc_mix.extend_from_slice(b"XXXX");
        trunc_mix.extend_from_slice(&make_idat(&[&z2[..5], &z2[5..]]));
        trunc_mix.extend_from_slice(b"\x00\x01\x00\x00IDAT\x78\x9c");
        check("trunc_prefix_and_tail_mix", &trunc_mix);

        // 4. 0-byte / 1-byte leading IDATs + overlapping length/CRC + stored-block PNGs.
        let stored_png = make_idat(&[&z1]);
        let mut edge = Vec::new();
        edge.extend_from_slice(b"IDAT\x78\x9c"); // i < 4
        edge.extend_from_slice(&make_idat(&[b"", &[0x78], &z1[..2], b"", &z1[2..]]));
        edge.extend_from_slice(&stored_png);
        check("edge_short_and_i_lt_4", &edge);

        // 5. Pseudo-random soup of valid chunks, bogus chunks, 0-byte chunks, truncated headers,
        // nested wrappers, and noise (64 seeds).
        let mut rng = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for seed in 0..64 {
            let mut buf = Vec::new();
            let pieces = 4 + (next() as usize % 20);
            for _ in 0..pieces {
                match next() % 9 {
                    0 => buf.extend_from_slice(&make_idat(&[&z1[..2], b"", &z1[2..]])),
                    1 => buf.extend_from_slice(&make_idat(&[&z2])),
                    2 => buf.extend_from_slice(b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00"),
                    3 => buf.extend_from_slice(b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00"),
                    4 => buf.extend_from_slice(b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00"),
                    5 => buf.extend_from_slice(b"\x00\x00\x00\x01IDAT\x78\x9c\x00\x00\x00"),
                    6 => buf.extend_from_slice(b"\x00\x10\x00\x00IDAT\x78\x9c\x01\x02"),
                    7 => {
                        // Wrap current buffer inside an outer IDAT with a zlib header.
                        let inner = core::mem::take(&mut buf);
                        let mut payload = vec![0x78, 0x9c, (next() & 0xff) as u8, (next() & 0xff) as u8];
                        payload.extend_from_slice(&inner);
                        buf = make_idat(&[&payload]);
                    }
                    _ => {
                        let n = (next() as usize) % 7;
                        for _ in 0..n {
                            buf.push((next() & 0xff) as u8);
                        }
                    }
                }
            }
            check(&format!("rand_{seed}"), &buf);
        }
    }

    /// A stray 1-byte `IDAT` chunk whose 4-byte CRC starts with a zlib header (`78 9c`) is still
    /// a skip-list candidate (matching `b146b444` / `FORMAT.md`) while `idat_chunks` rejects it as
    /// a stream, so `b146b444` skip-list deltas (`04 00 02` keeping candidates 0 and 3) encode and
    /// decode identically.
    #[cfg(feature = "corrections")]
    #[test]
    fn stray_one_byte_idat_matches_v1_skip_list() {
        let r1 = text(51, 30_000);
        let mut r1_ed = r1.clone();
        r1_ed[10_000] ^= 1;
        let r2 = text(52, 30_000);
        let r3 = text(53, 30_000);
        let mut r3_ed = r3.clone();
        r3_ed[10_000] ^= 1;
        let p1 = png(&r1, 4096);
        let p1_ed = png(&r1_ed, 4096);
        let stray = b"\x00\x00\x00\x01IDAT\x78\x9c\x00\x00\x00\x00\x00\x00\x00IEND\xae\x42\x60\x82";
        let p2 = png(&r2, 4096);
        let p3 = png(&r3, 4096);
        let p3_ed = png(&r3_ed, 4096);
        let base = [&p1[..], stray, &p2, &p3].concat();
        let new = [&p1_ed[..], stray, &p2, &p3_ed].concat();

        let png_scan = super::Scan::from_flags(super::Scan::PNG).unwrap();
        assert_eq!(super::Candidates::new(&base, png_scan).count(), 4);
        assert_eq!(super::streams(&base, png_scan, 1, None, &[]).len(), 3);

        let delta = crate::encode(&base, &new);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let (flags, mut pos) = crate::read_varint(&delta[1..]).unwrap();
        pos += 1;
        assert_ne!(flags & super::Scan::SKIPS, 0, "expected skip list in delta");
        let (_new_len, n) = crate::read_varint(&delta[pos..]).unwrap();
        pos += n;
        let (count, n) = crate::read_varint(&delta[pos..]).unwrap();
        pos += n;
        for _ in 0..count {
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
            pos += 1; // kind byte
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
        }
        // Form 0, 2 kept candidates: index 0 and index 3 (delta 3 - 0 - 1 = 2) -> [0x04, 0x00, 0x02].
        assert_eq!(&delta[pos..pos + 3], &[0x04, 0x00, 0x02]);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    /// PNGs whose first `IDAT` chunk has 0 or 1 bytes (splitting the 2-byte zlib header) are not
    /// expanded as PNG streams and round-trip losslessly as raw bytes; a 0-byte `IDAT` followed by
    /// a `>= 2`-byte `IDAT` holding the zlib header scans cleanly at the second chunk.
    #[test]
    fn short_first_idat_pngs_round_trip_as_raw_bytes() {
        let make_png = |rows: &[u8], splits: &[usize]| -> Vec<u8> {
            let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
            let mut put = |kind: &[u8], data: &[u8]| {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                out.extend_from_slice(kind);
                out.extend_from_slice(data);
                out.extend_from_slice(&super::crc32(&[kind, data]).to_be_bytes());
            };
            put(b"IHDR", &[0, 0, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0]);
            let z = miniz_oxide::deflate::compress_to_vec_zlib(rows, 6);
            let mut at = 0;
            for &len in splits {
                put(b"IDAT", &z[at..at + len]);
                at += len;
            }
            put(b"IDAT", &z[at..]);
            put(b"IEND", &[]);
            out
        };
        let rows = text(61, 8000);
        let mut edited = rows.clone();
        edited[1000] ^= 1;
        let png_scan = super::Scan::from_flags(super::Scan::PNG).unwrap();

        for splits in [&[1usize][..], &[0, 1][..]] {
            let base = make_png(&rows, splits);
            let new = make_png(&edited, splits);
            assert!(super::streams(&base, png_scan, 1, None, &[]).is_empty(), "splits {splits:?} must not scan as PNG");
            for level in [2, 3, 5] {
                let delta = crate::encode_with(&base, &new, crate::Options::level(level));
                assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            }
        }
        // Leading 0-byte IDAT followed by a >= 2-byte IDAT holding the full zlib stream scans at chunk 2.
        let base_zero = make_png(&rows, &[0]);
        let new_zero = make_png(&edited, &[0]);
        assert_eq!(super::streams(&base_zero, png_scan, 1, None, &[]).len(), 1);
        for level in [2, 3, 5] {
            let delta = crate::encode_with(&base_zero, &new_zero, crate::Options::level(level));
            assert_eq!(crate::decode(&base_zero, &delta).unwrap(), new_zero);
        }
    }
}

/// Research (`knobs`): each rebuilt piece's model inputs as the encoder priced them (printed in
/// the manifest's order with `NDT_PIECEPRINT=1`), and each decoded piece's time.
#[cfg(feature = "knobs")]
pub(crate) mod research {
    use super::{Deflating, Kind};

    /// Research (`NDT_RESIDPRINT=1`, hist round 45): a coded container pass's residual check:
    /// whether it expanded PNG images and kept skip ranges, the compressed bytes and count of the
    /// changed streams it could expand (before their analysis), and its delta's size (the layer's
    /// header and the inner delta, then the inner delta alone).
    pub(crate) fn print_residual((png, skips): (bool, bool), (compressed, streams): (usize, usize), (header, inner): (usize, usize)) {
        if crate::tune::get("RESIDPRINT", 0) == 1 {
            std::eprintln!("NDTRESID {} {} {compressed} {streams} {} {inner}", u8::from(png), u8::from(skips), header + inner);
        }
    }
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    static NOTED: std::sync::Mutex<BTreeMap<usize, String>> = std::sync::Mutex::new(BTreeMap::new());
    pub(crate) static PIECES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    std::thread_local! {
        static DEFLATED: core::cell::Cell<usize> = const { core::cell::Cell::new(usize::MAX) };
    }

    /// Plain bytes the last following deflated (on this thread).
    pub(crate) fn set_deflated(n: usize) {
        DEFLATED.with(|d| d.set(n));
    }

    pub(super) fn note_piece(start: usize, kind: Kind, (level, steps): Deflating, plain: usize, these: usize, time: u64) {
        if crate::tune::get("PIECEPRINT", 0) == 0 {
            return;
        }
        let deflated = if kind == Kind::ZlibFollowed { DEFLATED.with(core::cell::Cell::get) } else { plain };
        let line = alloc::format!("{kind:?} {level} {plain} {these} {} {deflated} {time}", steps.map_or(-1, |s| i64::try_from(s).unwrap_or(-1)));
        NOTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(start, line);
    }

    pub(crate) fn print_piece(start: usize) {
        if let Some(line) = NOTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&start) {
            std::eprintln!("PIECE {line}");
        }
    }

    /// The decoded pieces so far (`kind plain these ns` each), then cleared.
    pub(crate) fn take_pieces() -> Vec<String> {
        core::mem::take(&mut *PIECES.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::*;

    pub(crate) fn idat_chunks_check(data: &[u8], i: usize) -> Option<(usize, Vec<usize>, Vec<u8>)> {
        idat_chunks(data, i)
    }

    pub(crate) fn read_scan_check(delta: &[u8]) -> Result<usize, Error> {
        let (_scan, pos) = read_scan(delta)?;
        Ok(pos)
    }

    pub(crate) fn deflate_start_check(data: &[u8], i: usize) -> Option<usize> {
        deflate_start(data, i)
    }

    pub(crate) fn pdf_zlib_start_check(data: &[u8], i: usize) -> Option<usize> {
        pdf_zlib_start(data, i)
    }

    pub(crate) fn xz_params_read_check(data: &[u8]) -> Result<(u8, u8, u64), Error> {
        let p = XzParams::read(data)?;
        Ok((p.preset, p.check, p.block_size))
    }

    pub(crate) fn follow_memory_check(place: (usize, usize, bool, usize), own: bool) -> usize {
        follow_memory(place, own)
    }

    pub(crate) fn piece_memory_check(kind_id: u8, lens: (usize, usize), these: &[u8], place: Option<((usize, usize, bool, usize), bool)>) -> usize {
        let kind = match kind_id {
            0 => Kind::Corrected,
            1 => Kind::CorrectedPng,
            2 => Kind::Followed,
            3 => Kind::FollowedPng,
            4 => Kind::ZlibFollowed,
            #[cfg(feature = "zstd")]
            5 => Kind::Zstd,
            _ => Kind::Deflate,
        };
        match place {
            Some((p, own)) => {
                let single = [(p, own.then_some(&[][..]))];
                piece_memory(kind, lens, these, &single)
            }
            None => piece_memory(kind, lens, these, &[]),
        }
    }
}
