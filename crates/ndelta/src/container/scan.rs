//! Finding the compressed streams in data: signatures, candidates, limits, the streams found
//! ahead by several threads, and the skips a delta records.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;
use crate::grow::Grow;

/// Deflate streams shorter than this stay as they are.
pub(super) const MIN_STREAM: usize = 32;
/// Inflating stops at this much plain text per stream, and at `MAX_PLAIN` over all of them,
/// so that a hostile base cannot make the decoder inflate without end.
pub(super) const MAX_STREAM_PLAIN: usize = 256 << 20;
pub(super) const MAX_PLAIN: usize = 1 << 30;
/// With [`Scan::big`], per stream and over all (bounded by memory: the decoder holds the base's
/// and the new data's plain texts). On 32-bit targets, as much as one allocation with codec slack
/// can hold; a candidate or total crossing it below the 4 GiB format limit refuses with
/// [`Error::TooLarge`].
const MAX_STREAM_PLAIN_BIG: usize = if usize::BITS > 32 { 4 << 30 } else { isize::MAX as usize - 512 };
/// The same over all streams in version 2, which also expands xz streams (on 32-bit targets
/// as much as one allocation with codec slack can hold: `4 << 30` wrapped to 0 there).
const MAX_PLAIN_XZ: usize = if usize::BITS > 32 { 4 << 30 } else { isize::MAX as usize - 512 };
/// The format's 4 GiB limit for [`Scan::big`] and for xz/zstd scans (independent of `usize::BITS`).
#[cfg(any(test, not(target_pointer_width = "64")))]
const FORMAT_MAX_BIG: u64 = 4 << 30;

/// How a stream is compressed.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(ndelta_knobs, derive(Debug))]
pub(super) enum Kind {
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
    pub(super) const fn png(self) -> bool {
        matches!(self, Self::Png | Self::ZlibPng | Self::CorrectedPng | Self::FollowedPng)
    }

    /// Whether it is compressed by another method than deflate (xz or zstd).
    pub(super) const fn other_method(self) -> bool {
        matches!(self, Self::Xz | Self::Zstd)
    }

    /// Whether it is rebuilt from corrections.
    pub(super) const fn corrected(self) -> bool {
        matches!(self, Self::Corrected | Self::CorrectedPng | Self::Followed | Self::FollowedPng)
    }

    /// Minimum bytes a valid rebuilt stream of this kind occupies in the output.
    pub(super) const fn min_stream_len(self) -> usize {
        match self {
            Self::Xz => 32,
            Self::Zstd => 5,
            Self::Png | Self::ZlibPng | Self::CorrectedPng | Self::FollowedPng => 20,
            Self::Deflate | Self::Zlib | Self::ZlibFollowed | Self::Corrected | Self::Followed => 2,
        }
    }
}

/// A compressed stream in the data: where its compressed bytes are, and its plain text.
pub(super) struct Stream {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) plain: Vec<u8>,
    pub(super) kind: Kind,
    /// Where a zip entry's name is in the data.
    pub(super) name: Option<core::ops::Range<usize>>,
    /// Whether it is a PDF's zlib stream.
    pub(super) pdf: bool,
    /// Where the scan found it (its signature) and where it went on after it.
    pub(super) scanned: core::ops::Range<usize>,
}

/// An xz stream's magic bytes.
pub(super) const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";
/// Plain text of xz streams is limited to this per stream (xz archives of whole source trees
/// run to gigabytes; their deflate counterparts stay below `MAX_STREAM_PLAIN`); zstd frames'
/// too.
pub(super) const MAX_XZ_PLAIN: usize = 2 << 30;
/// A zstd frame's magic bytes.
pub(super) const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

fn u16_at(data: &[u8], i: usize) -> usize {
    usize::from(data[i]) | usize::from(data[i + 1]) << 8
}

/// Where the deflate data of a gzip member or zip entry starting at `i` begins.
#[cfg(any(test, kani))]
pub(super) fn deflate_start(data: &[u8], i: usize) -> Option<usize> {
    deflate_start_with(data, i, |p| Some(p + data.get(p..)?.iter().position(|&b| b == 0)?))
}

/// [`deflate_start`], a gzip header's name and comment ending at the NUL `nul(p)` finds at or
/// after `p` (a scan's [`Nuls`]: many headers without one were each searched to the data's end,
/// in time quadratic in the data; council round 17, Neon M1).
pub(super) fn deflate_start_with(data: &[u8], i: usize, mut nul: impl FnMut(usize) -> Option<usize>) -> Option<usize> {
    let rest = &data[i..];
    if rest.len() >= 18 && rest[..3] == [0x1f, 0x8b, 8] {
        let flags = rest[3];
        if flags & 0xe0 != 0 {
            return None;
        }
        let mut p = i + 10;
        if flags & 4 != 0 {
            p += 2 + u16_at(rest, 10);
        }
        for name in [8u8, 16] {
            if flags & name != 0 {
                p = nul(p)? + 1;
            }
        }
        if flags & 2 != 0 {
            p += 2;
        }
        return (p < data.len()).then_some(p);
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
pub(super) struct Signatures<'a> {
    data: &'a [u8],
    next: [Option<usize>; 6],
    /// Which of `SIGNATURES` are searched for: the xz and zstd magics, PDF streams and PNG
    /// chunks only if the scan includes them.
    wanted: [bool; 6],
}

const SIGNATURES: [&[u8]; 6] = [&[0x1f, 0x8b, 8], b"PK\x03\x04", XZ_MAGIC, b"stream", b"IDAT", ZSTD_MAGIC];

impl<'a> Signatures<'a> {
    pub(super) fn new(data: &'a [u8], scan: Scan) -> Self {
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
    pub(super) fn at_or_after(&mut self, from: usize) -> Option<usize> {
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
#[cfg(test)]
pub(super) fn inflate(data: &[u8], limit: usize, stated: Option<usize>, over: &mut bool) -> Option<(usize, Vec<u8>)> {
    let mut hit = 0u8;
    let r = inflate_walked(data, limit, stated, (&mut hit, &mut 0));
    *over |= hit != 0;
    r
}

/// [`inflate`], adding to `walked` what it read and made, a stream or not, setting `hit` bit 0
/// where it holds more than `limit` and bit 1 where growing the output failed.
pub(super) fn inflate_walked(data: &[u8], limit: usize, stated: Option<usize>, (hit, walked): (&mut u8, &mut usize)) -> Option<(usize, Vec<u8>)> {
    let mut oom = false;
    let s = ndelta_deflate::inflate::inflate_walked(data, limit, stated, (&mut oom, walked))
        .map_err(|e| *hit |= u8::from(e == ndelta_deflate::Error::Limit) | (u8::from(oom) << 1))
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
fn stream_limit(data: &[u8], i: usize, pdf: bool, scan: Scan, stream_max: u64) -> (u64, Option<usize>) {
    let stated = if pdf { None } else { crate::zip::local_entry(&data[i..], 0) }.map(|e| e.size);
    let limit = if scan.big { stated.map_or(MAX_STREAM_PLAIN as u64, |size| size.min(stream_max)) } else { stream_max };
    // A size beyond the address space (32-bit targets) as the largest, as on 64-bit targets.
    let stated = stated.map(|size| usize::try_from(size).unwrap_or(usize::MAX));
    let gzip = data.last_chunk().filter(|_| i == 0 && data.starts_with(&[0x1f, 0x8b]));
    let gzip = gzip.and_then(|&end| usize::try_from(u32::from_le_bytes(end)).ok());
    (limit, stated.or(gzip).filter(|&size| size > 0))
}

/// Plain text a scan expands per stream and over all streams (clamped to what one allocation
/// holds on 32-bit targets).
pub(super) const fn limits(scan: Scan) -> (usize, usize) {
    if scan.big {
        (MAX_STREAM_PLAIN_BIG, MAX_STREAM_PLAIN_BIG)
    } else if scan.xz || scan.zstd {
        (MAX_STREAM_PLAIN, MAX_PLAIN_XZ)
    } else {
        (MAX_STREAM_PLAIN, MAX_PLAIN)
    }
}

/// Plain text the format allows a scan per stream and over all streams (independent of
/// `usize::BITS`, so 32-bit targets return [`Error::TooLarge`] instead of silently skipping
/// streams that cross their smaller address space).
const fn limits_u64(scan: Scan) -> (u64, u64) {
    #[cfg(target_pointer_width = "64")]
    {
        let (s, m) = limits(scan);
        (s as u64, m as u64)
    }
    #[cfg(not(target_pointer_width = "64"))]
    if scan.big {
        (FORMAT_MAX_BIG, FORMAT_MAX_BIG)
    } else if scan.xz || scan.zstd {
        (MAX_STREAM_PLAIN as u64, FORMAT_MAX_BIG)
    } else {
        (MAX_STREAM_PLAIN as u64, MAX_PLAIN as u64)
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
pub(super) fn streams(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>]) -> Vec<Stream> {
    streams_within(data, scan, threads, known, skips, usize::MAX).unwrap_or_default()
}

/// [`streams`] within `budget` bytes (`usize::MAX`: no budget), on one thread: the scan's
/// tables (the copy of `data` the streams are expanded into, twice as it is moved once it
/// holds them, and, for PNG streams, a chain joined, twice as the next is joined beside it, and
/// the chunk index, its chunks counted first: three times as it grows), each
/// stream's plain text three times (as it grows and is expanded) and its entries, and a
/// candidate inflating at most a third of what is left. A candidate that holds more than that, below what the scan allows it, is too large:
/// what the scan would find is not known.
pub(super) fn streams_within(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>], budget: usize) -> Result<Vec<Stream>, Error> {
    let (_, max_plain) = limits(scan);
    let widest = if scan.xz || scan.zstd { MAX_XZ_PLAIN } else { MAX_STREAM_PLAIN };
    let (stream_max_64, max_plain_64) = limits_u64(scan);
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
    let idat = Idat::new(if scan.png { data } else { &[] }).ok_or(Error::TooLarge)?;
    let mut ahead = found_ahead(data, scan, threads, known, skips, &idat);
    let mut nuls = Nuls::default();
    // What the candidates not taken read and inflated: past [`most_walked`] too large.
    let mut walked = 0u64;
    let mut joined = Joined::NEW;
    let mut found = Vec::new();
    let mut total = 0;
    let mut signatures = Signatures::new(data, scan);
    let mut i = 0;
    let mut k = 0;
    let mut skip = Skips::new(skips);
    while i < data.len() && (total as u64) < max_plain_64 {
        let Some(next) = signatures.at_or_after(i) else {
            break;
        };
        i = next;
        if let Some(end) = skip.over(i) {
            i = end;
            continue;
        }
        let left = max_plain - total;
        let left_64 = max_plain_64 - total as u64;
        while ahead.get(k).is_some_and(|a| a.0 < i) {
            ahead[k].1 = None;
            k += 1;
        }
        let cap = left.min(if budget == usize::MAX { usize::MAX } else { (budget - used) / 3 });
        let mut over = false;
        // A result found ahead as one found here (a stream fitting `cap`, or a failure whose
        // effective limit matched `found_ahead`), else found here.
        let mut cost = 0;
        let stream = if let Some((stream, w)) = ahead.get_mut(k).filter(|a| a.0 == i).and_then(|a| a.1.take()).filter(|(s, w)| match s {
            Some((s, _)) => s.plain.len() <= cap,
            None => *w <= cap && (cap == max_plain || cap >= widest),
        }) {
            cost = w;
            stream
        } else {
            nuls.forget_before(i);
            let start = deflate_start_with(data, i, |p| nuls.at_or_after(data, p));
            stream_at(data, i, scan, (stream_max_64, left_64, cap), known, (&idat, Some(&mut joined)), (start, &mut cost, &mut over))
        };
        if over {
            return Err(Error::TooLarge);
        }
        let Some((stream, end)) = stream else {
            // Inflated again at the next candidate inside it, overlapping ones (a gzip header
            // whose stored block holds the next header, down to a failing end) walked each
            // other's data: time quadratic in it, minutes with a memory limit too (council round
            // 17, Neon M1).
            walked = walked.saturating_add(cost as u64);
            if walked > most_walked(data) {
                return Err(Error::TooLarge);
            }
            i += 1;
            continue;
        };
        total += stream.plain.len();
        // Saturating throughout: a stream of 4/3 GiB passed 32 bits (council round 13, Sol M1).
        used = used.saturating_add(stream.plain.len().saturating_add(size_of::<Stream>()).saturating_mul(3).saturating_add(48));
        if used > budget {
            return Err(Error::TooLarge);
        }
        found.grown(stream)?;
        i = end;
    }
    Ok(found)
}

/// What the candidates a scan of `len` bytes does not take may read and inflate in all: 16 bytes
/// a byte of it and 4 MiB (a stream cut short, or past what is left, inflates to its end first;
/// real data has few such, and they fail early).
const fn most_walked_len(len: usize) -> u64 {
    (len as u64).saturating_mul(16).saturating_add(4 << 20)
}

fn most_walked(data: &[u8]) -> u64 {
    most_walked_len(data.len())
}

/// Signatures (where) and the stream found at each (what [`stream_at`] gives with all the
/// plain text allowed left) with what it read and made (`None`: not tried).
type Ahead = Vec<(usize, Option<(Option<(Stream, usize)>, usize)>)>;

/// What [`found_ahead`]'s three lists (the streams found in their slots, each a lock and an
/// entry at most, the streams, the entries) hold a signature tried.
const AHEAD_BYTES: usize = 3 * (size_of::<(usize, Option<(Option<(Stream, usize)>, usize)>)>() + 16);

/// The most signatures [`found_ahead`] tries: its lists hold at most what one `Vec` holds.
const MOST_AHEAD: usize = isize::MAX.unsigned_abs() / AHEAD_BYTES;

/// Data at least this long is scanned on more than one thread: a thread costs about as much to
/// start as inflating a few KiB.
pub(super) const PARALLEL_SCAN: usize = 1 << 16;

/// The streams at every signature of `data` (see [`streams`]), found on `threads` (none on
/// one). Large streams' (`Scan::big`) are not: on several threads at once they would take
/// gigabytes each. Once those found hold as much plain text as a scan takes, the rest are not
/// tried (a scan stops there).
fn found_ahead(data: &[u8], scan: Scan, threads: usize, known: Option<Known<'_>>, skips: &[core::ops::Range<usize>], idat: &Idat) -> Ahead {
    if threads < 2 || scan.big || data.len() < PARALLEL_SCAN {
        return Vec::new();
    }
    let mut at = Vec::new();
    let mut candidates = Candidates::new(data, scan);
    let mut skip = Skips::new(skips);
    // Ahead results only save time: their lists hold at most 4 times the data (160 MB of zstd
    // signatures held 6.8 GB without a memory limit, 170 bytes a signature; C19).
    let most = MOST_AHEAD.min(data.len() / AHEAD_BYTES * 4);
    while let Some(next) = candidates.next() {
        if let Some(end) = skip.over(next) {
            candidates.from = end;
            continue;
        }
        // Not a PNG stream whose chain joins later chunks: the scan below takes those in order
        // through one `Joined`, so converging heads share their tail instead of walking it per
        // head on parallel threads.
        let chained = || idat.find(next).is_some_and(|k| idat.chunks[k].next != NO_CHUNK);
        if !(scan.png && data[next..].starts_with(b"IDAT") && chained()) {
            // The streams found ahead, their slots and the entries below, at most `most`: past
            // that none are found ahead (on 32-bit targets 160 MB of zstd signatures asked for
            // more than a `Vec` holds and panicked, council round 14, Neon L5); the scan below
            // finds them in turn.
            if at.len() == most {
                return Vec::new();
            }
            // With its deflate data's start, found in order (its NULs searched once).
            #[allow(clippy::disallowed_methods)] // at most `MOST_AHEAD`
            at.push((next, candidates.start(next)));
        }
    }
    if at.len() < 2 {
        return Vec::new();
    }
    let (_, max_plain) = limits(scan);
    let (stream_max_64, max_plain_64) = limits_u64(scan);
    // Nor once probes walked as much as a scan does ([`most_walked`]): counted in 16-byte units
    // so an `AtomicUsize` holds it on 32-bit targets too, with `stop` latching once reached.
    let walked_limit = data.len().saturating_add(256 << 10);
    let (held, walked, stop) = (
        core::sync::atomic::AtomicUsize::new(0),
        core::sync::atomic::AtomicUsize::new(0),
        core::sync::atomic::AtomicBool::new(false),
    );
    let found = crate::parallel(at.len(), threads, |k| {
        if stop.load(core::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let (mut cost, mut over) = (0, false);
        let stream = stream_at(data, at[k].0, scan, (stream_max_64, max_plain_64, max_plain), known, (idat, None), (at[k].1, &mut cost, &mut over));
        let (add, full) = if let Some((s, _)) = &stream {
            (s.len >> 4, held.fetch_add(s.plain.len(), core::sync::atomic::Ordering::Relaxed).saturating_add(s.plain.len()) >= max_plain)
        } else {
            let add = cost >> 4;
            if over {
                cost = usize::MAX;
            }
            (add, false)
        };
        if full || walked.fetch_add(add, core::sync::atomic::Ordering::Relaxed).saturating_add(add) > walked_limit {
            stop.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        Some((stream, cost))
    });
    #[allow(clippy::disallowed_methods)] // at most `MOST_AHEAD`
    at.into_iter().map(|a| a.0).zip(found).collect()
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
#[cfg(test)]
pub(super) fn may_start(data: &[u8], i: usize, scan: Scan) -> bool {
    may_start_with(data, i, scan, |p| Some(p + data.get(p..)?.iter().position(|&b| b == 0)?))
}

/// [`may_start`], a gzip header's NULs found by `nul` ([`deflate_start_with`]).
fn may_start_with(data: &[u8], i: usize, scan: Scan, nul: impl FnMut(usize) -> Option<usize>) -> bool {
    let rest = &data[i..];
    if (scan.xz && rest.starts_with(XZ_MAGIC)) || (scan.zstd && rest.starts_with(ZSTD_MAGIC)) {
        return true;
    }
    if scan.png && rest.starts_with(b"IDAT") {
        #[cfg(any(all(test, feature = "std"), ndelta_research))]
        count_idat_step(data);
        return rest.get(4..6).is_some_and(|h| zlib_header(h[0], h[1]));
    }
    if scan.pdf && rest.starts_with(b"stream") {
        return pdf_zlib_start(data, i).is_some();
    }
    deflate_start_with(data, i, nul).is_some()
}

/// The candidates of `data` in order (scan flag 256): the signatures where a stream may start
/// ([`may_start`]), found without inflating. A gzip header's name and comment end at the NULs
/// a memo of those found so far gives ([`Nuls`]), so that data of many gzip headers without one
/// is walked in linear time, not searched to its end at each.
pub(super) struct Candidates<'a> {
    data: &'a [u8],
    scan: Scan,
    signatures: Signatures<'a>,
    pub(super) from: usize,
    nuls: Nuls,
}

impl<'a> Candidates<'a> {
    pub(super) fn new(data: &'a [u8], scan: Scan) -> Self {
        Self { data, scan, signatures: Signatures::new(data, scan), from: 0, nuls: Nuls::default() }
    }

    /// Where the deflate data of the gzip member or zip entry at the candidate `i` begins
    /// ([`deflate_start`]).
    pub(super) fn start(&mut self, i: usize) -> Option<usize> {
        let (data, nuls) = (self.data, &mut self.nuls);
        deflate_start_with(data, i, |p| nuls.at_or_after(data, p))
    }
}

impl Iterator for Candidates<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        loop {
            let i = self.signatures.at_or_after(self.from)?;
            self.from = i + 1;
            self.nuls.forget_before(i);
            let (data, nuls) = (self.data, &mut self.nuls);
            let candidate = may_start_with(data, i, self.scan, |p| nuls.at_or_after(data, p));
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
            #[allow(clippy::disallowed_methods)] // those of a gzip header's extra field and name: 64 Ki and a few at most
            self.found.push_back(nul);
            self.searched = nul + 1;
            if nul >= p {
                return Some(nul);
            }
        }
    }

    /// Forgets the NULs before `i`, and the data before it is searched: the gzip headers asked
    /// about later start at `i` or after (the NULs of a long run before the first candidate
    /// were all held; C20 sweep N1).
    fn forget_before(&mut self, i: usize) {
        while self.found.front().is_some_and(|&nul| nul < i) {
            self.found.pop_front();
        }
        self.searched = self.searched.max(i);
    }
}

/// The skip list (scan flag 256) of `base`, whose scan without one takes `streams`, for those
/// `skip` marks: each skipped stream's candidates are skipped and each other stream's first one
/// is kept; the rest (the scan tries them and finds none, or they are inside a stream it takes)
/// take whichever mark codes shorter, and the shorter form is written (form 0 on a tie).
/// Empty where nothing is skipped; `None` where the marks are more than a `Vec` holds (8 bytes
/// a candidate: on 32-bit targets 2^27 in skipped streams doubled to 2 GiB and panicked;
/// council round 14 sweep).
pub(super) fn skip_list(base: &[u8], scan: Scan, streams: &[Stream], skip: &[bool]) -> Option<Vec<u8>> {
    if !skip.contains(&true) {
        return Some(Vec::new());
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
            marks.grown((j, skip[k])).ok()?;
        }
    }
    debug_assert_eq!(marks.iter().filter(|m| !m.1).count(), skip.iter().filter(|&&s| !s).count(), "every kept stream starts at a candidate");
    // Form 0: the kept candidates (the rest skipped).
    #[allow(clippy::disallowed_methods)] // fewer than the marks, and smaller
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
            #[allow(clippy::disallowed_methods)] // fewer than the marks, and smaller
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
    Some(if runs.len() < list.len() { runs } else { list })
}

/// The skip list of a container header (scan flag 256) as the ranges of `base` its scan passes
/// over: from each run of skipped candidates to the next kept one, or to the base's end. The
/// candidates are walked up to the one after the last the list names; the memory taken is in
/// proportion to the list.
pub(super) fn read_skips(delta: &[u8], pos: &mut usize, base: &[u8], scan: Scan) -> Result<Vec<core::ops::Range<usize>>, Error> {
    let (flips, runs) = skip_flips(delta, pos)?;
    // A range for every two flips, and the last one's: room made once (32-bit targets: 2^27
    // ranges, 8 bytes each, doubled past what a `Vec` holds; council round 15, Sol M1).
    let mut ranges = crate::held(flips.len() / 2 + 1)?;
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
                #[allow(clippy::disallowed_methods)] // within the room held
                Some(from) => ranges.push(from..c),
                None => start = Some(c),
            }
            f += 1;
        }
        j += 1;
    }
    if let Some(from) = start {
        #[allow(clippy::disallowed_methods)] // within the room held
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
pub(super) fn skip_flips(delta: &[u8], pos: &mut usize) -> Result<(Vec<usize>, bool), Error> {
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
    // The candidate indexes where the mark changes, from kept at the first: at most two an entry
    // and one more, room made once (32-bit targets: 2^27 entries in 128 MiB doubled the flips
    // past what a `Vec` holds and panicked, before any limit; council round 15, Neon M1).
    let mut flips: Vec<usize> = crate::held(2 * count + 1)?;
    if head & 1 == 0 {
        // Kept candidates: skipped from the first, kept at each listed one (a flip at an index
        // flipped at already cancels it).
        let flip = |flips: &mut Vec<usize>, at: usize| {
            if flips.last() == Some(&at) {
                flips.pop();
            } else {
                #[allow(clippy::disallowed_methods)] // within the room held: two an entry and one more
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
            #[allow(clippy::disallowed_methods)] // within the room held: one an entry
            flips.push(at);
        }
    }
    Ok((flips, head & 1 == 1))
}

/// The stream at the signature at `i`, if one of at most `left_64` bytes of plain text is there,
/// and where the scan goes on after it. Any larger `left_64` finds the same stream. At most `cap`
/// bytes are inflated (bounded by the budget and, on 32-bit targets, by one allocation): `over` is
/// set where a candidate holds more, below what the 64-bit format limit (`left_64` and `stream_max`)
/// allows.
fn stream_at(
    data: &[u8],
    i: usize,
    scan: Scan,
    (stream_max, left_64, cap): (u64, u64, usize),
    known: Option<Known<'_>>,
    (idat, joined): (&Idat, Option<&mut Joined>),
    (start, walked, over): (Option<usize>, &mut usize, &mut bool),
) -> Option<(Stream, usize)> {
    let other = |len, plain, kind| (Stream { start: i, len, plain, kind, name: None, pdf: false, scanned: i..i + len }, i + len);
    #[allow(clippy::cast_possible_truncation)] // `most.min(cap as u64) <= cap <= usize::MAX`
    let limit = |most: u64| most.min(cap as u64) as usize;
    let mut hit = 0u8;
    let (found, most) = if scan.xz && data[i..].starts_with(XZ_MAGIC) {
        let most = (MAX_XZ_PLAIN as u64).min(left_64);
        (xz_inflate(&data[i..], limit(most), (&mut hit, walked)).map(|(len, plain)| other(len, plain, Kind::Xz)), most)
    } else if scan.zstd && data[i..].starts_with(ZSTD_MAGIC) {
        let most = (MAX_XZ_PLAIN as u64).min(left_64);
        (zstd_inflate(&data[i..], (limit(most), most), (&mut hit, walked)).map(|(len, plain)| other(len, plain, Kind::Zstd)), most)
    } else if scan.png && data[i..].starts_with(b"IDAT") {
        let most = stream_max.min(left_64);
        (png_stream_at(data, i, limit(most), idat, joined, (&mut hit, walked)), most)
    } else {
        let pdf = scan.pdf && data[i..].starts_with(b"stream");
        let start = if pdf { pdf_zlib_start(data, i) } else { start }?;
        let (entry_max, stated) = stream_limit(data, i, pdf, scan, stream_max);
        let most = entry_max.min(left_64);
        let lim = limit(most);
        let found = match known.and_then(|known| known(&data[start..], lim)) {
            Some(found) => Some(found),
            None => inflate_walked(&data[start..], lim, stated, (&mut hit, walked)),
        };
        let name = data[i..].starts_with(b"PK\x03\x04").then(|| i + 30..i + 30 + u16_at(data, i + 26));
        let found = found.filter(|f| f.0 >= MIN_STREAM).map(|(len, plain)| (Stream { start, len, plain, kind: Kind::Deflate, name, pdf, scanned: i..start + len }, start + len));
        (found, most)
    };
    *over |= hit >= 2 || (hit != 0 && (cap as u64) < most);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `units` gzip headers each followed by a stored block of 10 bytes holding the next header,
    /// the last cut short: each candidate's stream runs through all after it and fails.
    fn chained_headers(units: usize) -> Vec<u8> {
        let unit = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0xf5, 0xff];
        unit.repeat(units)
    }

    /// Candidates that are no stream, inflated again from each overlapping one, take at most
    /// [`most_walked`] in all, on any number of threads, else the scan is too large (each
    /// inflated the rest of the data again: minutes for a megabyte, with a memory limit too;
    /// council round 17, Neon M1); a few such are as before.
    #[test]
    fn candidates_walking_each_other_are_too_large() {
        for threads in [1, 4] {
            assert_eq!(streams_within(&chained_headers(16), Scan::default(), threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
            assert_eq!(streams_within(&chained_headers(1 << 13), Scan::default(), threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge), "{threads} threads");
        }
    }

    /// `units` xz streams (`xz`) or zstd frames, each with an uncompressed chunk or raw block
    /// holding the next one's headers, whose next chunk or block it is, the last cut short: each
    /// candidate decodes all after it and fails.
    fn chained_streams(units: usize, xz: bool) -> Vec<u8> {
        let unit = if xz {
            let mut unit = vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0, 0];
            unit.extend_from_slice(&crc32(&[&[0, 0]]).to_le_bytes());
            let block = [2, 0, 0x21, 1, 0, 0, 0, 0];
            unit.extend_from_slice(&block);
            unit.extend_from_slice(&crc32(&[&block]).to_le_bytes());
            unit.extend_from_slice(&[1, 0, 23]);
            unit
        } else {
            vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0, 6 << 3, 0, 0]
        };
        unit.repeat(units)
    }

    /// Failed xz and zstd candidates count what they decoded into the walk ([`most_walked`]), on
    /// any number of threads: candidates inside another's uncompressed chunks or raw blocks
    /// decoded the rest each, time quadratic in it (C25, sweep W168); a few such are as before.
    #[test]
    fn xz_and_zstd_candidates_walking_each_other_are_too_large() {
        for xz in [true, false] {
            let scan = Scan { xz, zstd: !xz, ..Scan::default() };
            for threads in [1, 4] {
                assert_eq!(streams_within(&chained_streams(16, xz), scan, threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
                assert_eq!(streams_within(&chained_streams(1 << 13, xz), scan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge), "xz {xz}, {threads} threads");
            }
            let time = |units: usize| {
                let data = chained_streams(units, xz);
                let start = std::time::Instant::now();
                let _ = streams_within(&data, scan, 1, None, &[], usize::MAX);
                start.elapsed()
            };
            let (one, eight) = ((0..3).map(|_| time(1 << 10)).min().expect("three runs"), (0..3).map(|_| time(1 << 13)).min().expect("three runs"));
            assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "xz {xz}: {one:?} for 1,024 units, {eight:?} for 8,192");
        }
    }

    /// Gzip headers naming a file without a NUL to end it are searched once along a scan (each
    /// was searched to the data's end: quadratic; council round 17, Neon M1): their starts as
    /// before.
    #[test]
    fn gzip_names_are_searched_once_along_a_scan() {
        let mut d = [0x1f, 0x8b, 8, 8].repeat(64);
        d.extend_from_slice(b"name\0rest of the data");
        let mut nuls = Nuls::default();
        for i in (0..256).step_by(4) {
            nuls.forget_before(i);
            assert_eq!(deflate_start_with(&d, i, |p| nuls.at_or_after(&d, p)), deflate_start(&d, i), "{i}");
        }
        assert_eq!(nuls.found.len(), 1);
    }

    /// The NULs before a candidate are not held once it is reached: the search for a gzip
    /// header's name starts there (a base of NULs before a named gzip member held 8 bytes a NUL
    /// before any limit was checked, a capacity overflow on 32-bit targets past 2^27; C20 sweep
    /// N1).
    #[test]
    fn nuls_before_the_candidate_are_not_held() {
        let mut d = vec![0u8; 1 << 16];
        d.extend_from_slice(b"name\0");
        let mut nuls = Nuls::default();
        nuls.forget_before(1 << 16);
        assert_eq!(nuls.at_or_after(&d, 1 << 16), Some((1 << 16) + 4));
        assert_eq!(nuls.found.len(), 1);
        // Asked again after the candidate, and before it (not asked by the scan): the same NUL.
        assert_eq!(nuls.at_or_after(&d, (1 << 16) + 2), Some((1 << 16) + 4));
        assert_eq!(nuls.at_or_after(&d, (1 << 16) + 5), None);
    }

    /// Zero-output empty blocks in failed xz and zstd candidates count their consumed input bytes
    /// against [`most_walked`] (council round 18, Neon F3): a prefix of chained headers followed
    /// by empty blocks stays linear and fails with `TooLarge` even when decoded `plain` is tiny.
    #[test]
    fn xz_and_zstd_empty_blocks_count_input_walked() {
        #[cfg(feature = "zstd")]
        {
            // Zstd: K chained 9-byte units (each decoding 6 bytes of the next header) + L empty
            // 3-byte raw blocks `[0, 0, 0]` + reserved block type `[6, 0, 0]`.
            let zstd_empty = |k: usize, l: usize| {
                let mut d = [0x28u8, 0xb5, 0x2f, 0xfd, 0, 0, 6 << 3, 0, 0].repeat(k);
                d.extend_from_slice(&[0u8; 6]);
                d.extend(core::iter::repeat_n([0u8, 0, 0], l).flatten());
                d.extend_from_slice(&[6, 0, 0]);
                d
            };
            let zscan = Scan { zstd: true, ..Scan::default() };
            for threads in [1, 4] {
                assert_eq!(streams_within(&zstd_empty(2, 100), zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
                assert_eq!(streams_within(&zstd_empty(80, 35_000), zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge), "zstd {threads} threads");
            }
        }
        #[cfg(feature = "xz")]
        {
            // Xz: K 28-byte (4-byte-aligned) chained units + 24 dummy bytes + `[0, 0, 0, 0]` (end of
            // LZMA2 + 3 pad bytes) + L empty 16-byte xz blocks (valid header + `0` end + 3 pad) + 0xFF.
            let xz_empty = |k: usize, l: usize| {
                let mut unit = vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0, 0];
                unit.extend_from_slice(&crc32(&[&[0, 0]]).to_le_bytes());
                let block = [2, 0, 0x21, 1, 0, 0, 0, 0];
                unit.extend_from_slice(&block);
                unit.extend_from_slice(&crc32(&[&block]).to_le_bytes());
                unit.extend_from_slice(&[1, 0, 24, 0]);
                let mut d = unit.repeat(k);
                d.extend_from_slice(&[0u8; 24]);
                d.extend_from_slice(&[0u8; 4]);
                let mut empty_block = block.to_vec();
                empty_block.extend_from_slice(&crc32(&[&block]).to_le_bytes());
                empty_block.extend_from_slice(&[0u8; 4]);
                for _ in 0..l {
                    d.extend_from_slice(&empty_block);
                }
                d.push(0xff);
                d
            };
            let xscan = Scan { xz: true, ..Scan::default() };
            for threads in [1, 4] {
                assert_eq!(streams_within(&xz_empty(2, 100), xscan, threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
                assert_eq!(streams_within(&xz_empty(80, 7_000), xscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge), "xz {threads} threads");
            }
        }
    }

    /// `most_walked_len` uses `u64` arithmetic so it does not saturate at 32-bit `usize::MAX`
    /// (council round 18, Opus M3; council round 19, Astra B2).
    #[test]
    fn most_walked_uses_u64() {
        assert_eq!(most_walked_len(512 << 20), (8u64 << 30) + (4 << 20));
        assert_eq!(most_walked(&[0u8; 1024]), 16 * 1024 + (4 << 20));
    }

    /// When `left` is platform-clamped below the 64-bit format limit (`left < left_64`), a
    /// candidate hitting `left` sets `over` even with `cap == usize::MAX` instead of being
    /// silently skipped (council round 18, Neon F2; council round 19, Astra A3, Neon F3, Opus E2).
    #[test]
    fn stream_at_flags_over_below_format_limit() {
        let plain = vec![b'A'; 1000];
        let deflate = ndelta_deflate::zlib::deflate(&plain, ndelta_deflate::zlib::Settings {
            level: 6,
            mem_level: 8,
            window_bits: 15,
            strategy: ndelta_deflate::zlib::Strategy::Default,
            tool: ndelta_deflate::zlib::Tool::Zlib,
        });
        // Gzip wrapper around raw deflate.
        let mut gzip = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0];
        gzip.extend_from_slice(&deflate);
        gzip.extend_from_slice(&[0u8; 8]);
        let idat = Idat::new(&[]).expect("empty idat");
        let start = deflate_start(&gzip, 0);
        // Platform-clamped (`cap = 500 < left_64 = 4000`): must set `over`.
        let mut over = false;
        let found = stream_at(&gzip, 0, Scan::default(), (MAX_STREAM_PLAIN as u64, 4000, 500), None, (&idat, None), (start, &mut 0, &mut over));
        assert!(found.is_none() && over, "deflate platform clamp must set over");
        // Genuine format limit (`cap == left_64 == 500`): skip without `over`.
        let mut over = false;
        let found = stream_at(&gzip, 0, Scan::default(), (MAX_STREAM_PLAIN as u64, 500, 500), None, (&idat, None), (start, &mut 0, &mut over));
        assert!(found.is_none() && !over, "deflate format limit must not set over");
        // Zip entry under Scan::BIG with stated size 1000.
        let mut zip = vec![b'P', b'K', 3, 4, 20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        zip.extend_from_slice(&u32::try_from(deflate.len()).expect("deflate len fits u32").to_le_bytes());
        zip.extend_from_slice(&u32::try_from(plain.len()).expect("plain len fits u32").to_le_bytes());
        zip.extend_from_slice(&[0, 0, 0, 0]);
        zip.extend_from_slice(&deflate);
        let big = Scan { big: true, ..Scan::default() };
        let zstart = deflate_start(&zip, 0);
        let mut over = false;
        let found = stream_at(&zip, 0, big, (FORMAT_MAX_BIG, FORMAT_MAX_BIG, 500), None, (&idat, None), (zstart, &mut 0, &mut over));
        assert!(found.is_none() && over, "Scan::BIG platform clamp must set over");
        #[cfg(target_pointer_width = "32")]
        {
            // Leave headroom for inflate's SLACK (274 bytes) so `limit + SLACK <= isize::MAX`.
            assert_eq!(limits(big), (isize::MAX as usize - 512, isize::MAX as usize - 512));
            assert!(MAX_STREAM_PLAIN_BIG.checked_add(274).is_some_and(|n| isize::try_from(n).is_ok()));
            assert!(MAX_PLAIN_XZ.checked_add(274).is_some_and(|n| isize::try_from(n).is_ok()));
        }
        // Zstd frame under platform clamp.
        #[cfg(feature = "zstd")]
        {
            let zstd = ndelta_zstd::compress_stream_threads(&plain, 3, ndelta_zstd::Libzstd::V1_5_7, (1, usize::MAX)).expect("zstd compress");
            let zscan = Scan { zstd: true, ..Scan::default() };
            let mut over = false;
            let found = stream_at(&zstd, 0, zscan, (MAX_STREAM_PLAIN as u64, FORMAT_MAX_BIG, 500), None, (&idat, None), (None, &mut 0, &mut over));
            assert!(found.is_none() && over, "zstd platform clamp must set over");
            // Declared content_size (1000) > format limit `most` (800), with tighter `cap` (500):
            // must be rejected as format-ineligible without setting `over` (council r19, Opus E2).
            let fcs = (1000u16 - 256).to_le_bytes();
            let bh = ((1000u32 << 3) | (1 << 1) | 1).to_le_bytes();
            let zstd_sized = [0x28u8, 0xb5, 0x2f, 0xfd, 0x60, fcs[0], fcs[1], bh[0], bh[1], bh[2], b'A'];
            let mut over = false;
            let found = stream_at(&zstd_sized, 0, zscan, (MAX_STREAM_PLAIN as u64, 800, 500), None, (&idat, None), (None, &mut 0, &mut over));
            assert!(found.is_none() && !over, "zstd content_size > most must not set over");
        }
        // Xz stream under platform clamp.
        #[cfg(feature = "xz")]
        {
            let xz = ndelta_xz::encode(&plain, ndelta_xz::Params { level: 1, extreme: false, check: 4, block_size: 0 }).expect("xz encode");
            let xscan = Scan { xz: true, ..Scan::default() };
            let mut over = false;
            let found = stream_at(&xz, 0, xscan, (MAX_STREAM_PLAIN as u64, FORMAT_MAX_BIG, 500), None, (&idat, None), (None, &mut 0, &mut over));
            assert!(found.is_none() && over, "xz platform clamp must set over");
        }
    }

    /// `streams_within` must not reuse a `found_ahead` `None` probe when `cap` is tighter than
    /// the probe's effective limit, keeping T1 and T4 results identical (council r19, Astra A4 /
    /// Neon F1).
    #[cfg(feature = "zstd")]
    #[test]
    fn ahead_reuses_none_only_when_limit_matches() {
        // Two zstd candidates in a >64 KiB buffer so `found_ahead` runs at threads >= 2.
        // Candidate 1: truncated zstd frame declaring content_size = 50_000 (<= MAX_XZ_PLAIN).
        // Under a memory budget where `cap < 50_000`, T1 fails with `TooLarge` on the header
        // check, whereas `found_ahead` (with `cap = max_plain`) saw `Truncated` with tiny `w`.
        let mut data = vec![0u8; PARALLEL_SCAN + 4096];
        // Frame 0: tiny valid empty frame so `found_ahead` has >= 2 signatures.
        let tiny = [0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 0x00, 0x01, 0x00, 0x00];
        data[..tiny.len()].copy_from_slice(&tiny);
        // Frame 1: single-segment zstd header with 2-byte FCS = 50_000 - 256, truncated body.
        let fcs = (50_000u16 - 256).to_le_bytes();
        let truncated = [0x28u8, 0xb5, 0x2f, 0xfd, 0x60, fcs[0], fcs[1], 0x00];
        data[100..100 + truncated.len()].copy_from_slice(&truncated);
        let zscan = Scan { zstd: true, ..Scan::default() };
        // Budget leaves `(budget - 2*len)/3 ~ 10_000 < 50_000`, so both T1 and T4 must return TooLarge.
        let budget = data.len() * 2 + 30_000;
        let t1 = streams_within(&data, zscan, 1, None, &[], budget).map(|s| s.len());
        let t4 = streams_within(&data, zscan, 4, None, &[], budget).map(|s| s.len());
        assert_eq!(t1, Err(Error::TooLarge));
        assert_eq!(t4, t1);
        // If instead the frame declares content_size > MAX_XZ_PLAIN (3 GiB > 2 GiB), both T1 and
        // T4 skip it (content_size > most) and return Ok(1).
        let big_fcs = (3u32 << 30).to_le_bytes();
        let over_format = [0x28u8, 0xb5, 0x2f, 0xfd, 0xa0, big_fcs[0], big_fcs[1], big_fcs[2], big_fcs[3], 0x00];
        data[100..100 + over_format.len()].copy_from_slice(&over_format);
        let t1 = streams_within(&data, zscan, 1, None, &[], budget).map(|s| s.len());
        let t4 = streams_within(&data, zscan, 4, None, &[], budget).map(|s| s.len());
        assert_eq!(t1, Ok(1));
        assert_eq!(t4, t1);
    }

    /// Overlapping valid empty-block zstd frames stay bounded in `found_ahead` (charging `s.len >> 4`
    /// and latching `stop`) and match T1 exactly (council r19, Astra A7 / Neon F2).
    #[cfg(feature = "zstd")]
    #[test]
    fn found_ahead_bounds_empty_valid_zstd_probes() {
        // K chained 9-byte zstd headers followed by L empty raw blocks `[0, 0, 0]` and a final
        // empty raw block `[1, 0, 0]`: every candidate is a valid zstd frame spanning all L blocks.
        let (k, l) = (200usize, 22_000usize);
        let mut data = [0x28u8, 0xb5, 0x2f, 0xfd, 0, 0, 6 << 3, 0, 0].repeat(k);
        data.extend_from_slice(&[0u8; 6]);
        data.extend(core::iter::repeat_n([0u8, 0, 0], l).flatten());
        data.extend_from_slice(&[1, 0, 0]);
        assert!(data.len() >= PARALLEL_SCAN);
        let zscan = Scan { zstd: true, ..Scan::default() };
        // Directly inspect `found_ahead` with 2 workers to confirm `stop` leaves probes untried
        // (council r20, Astra B2 / Opus N2).
        let idat = Idat::new(&data).expect("idat");
        let ahead = found_ahead(&data, zscan, 2, None, &[], &idat);
        assert_eq!(ahead.len(), k);
        let tried = ahead.iter().filter(|(_, r)| r.is_some()).count();
        assert!(tried < k, "expected found_ahead to stop before trying all {k} probes, tried {tried}");
        let t1 = streams_within(&data, zscan, 1, None, &[], usize::MAX).expect("t1 ok");
        let t4 = streams_within(&data, zscan, 4, None, &[], usize::MAX).expect("t4 ok");
        assert_eq!(t1.len(), 1);
        assert_eq!(t4.len(), t1.len());
        assert_eq!(t4[0].start, t1[0].start);
        assert_eq!(t4[0].len, t1[0].len);
        assert_eq!(t4[0].plain, t1[0].plain);
    }

    /// Failed zstd compressed blocks that allocate large RLE literals before failing count those
    /// literal bytes against `walked` (council r19, Opus E1).
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_rle_literals_count_walked() {
        // 13-byte zstd frame: 6-byte header (window = 128 KiB) + 3-byte compressed block header
        // (last=1, type=2, size=4) + 3-byte RLE literals header (size_format=3, regen_size=0x1ffff
        // = 131_071) + 1 byte literal, missing sequences section -> Err(Truncated) after allocating
        // 131_071 literal bytes.
        let unit = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x38, 37, 0x00, 0x00, 0xfd, 0xff, 0x1f, 0x41];
        let mut oom = false;
        let mut read = 0usize;
        let mut out = Vec::new();
        assert!(ndelta_zstd::decode_frame_walked(&unit, (MAX_XZ_PLAIN, MAX_XZ_PLAIN as u64), &mut out, (&mut oom, &mut read)).is_err());
        assert!(!oom);
        assert!(read >= 131_071, "expected RLE literal bytes in read, got {read}");
        let zscan = Scan { zstd: true, ..Scan::default() };
        // Repeating 100 times (~1.3 KiB) -> ~13 MiB walked > 4 MiB + 16*1.3 KiB -> TooLarge.
        let data = unit.repeat(100);
        for threads in [1, 4] {
            assert_eq!(streams_within(&data, zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge));
        }
    }

    /// Zstd walk accounting must not double-count a prior block's literals when a subsequent
    /// compressed block has an empty body, and must commit raw block input bytes before reading
    /// the next block header at EOF (council r20, Astra E1).
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_empty_compressed_block_and_raw_eof_walk_accounting() {
        let zscan = Scan { zstd: true, ..Scan::default() };
        // Case 1: 17 repeats of a 131,071-literal block followed by an empty compressed block
        // (`05 00 00`). Total work is ~2.23 MiB (<= 4.19 MiB budget), matching reserved block
        // (`07 00 00`), not ~4.46 MiB from stale literals.
        let stale = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x38, 0x2c, 0x00, 0x00, 0xfd, 0xff, 0x1f, 0x41, 0x00, 0x05, 0x00, 0x00].repeat(17);
        for threads in [1, 4] {
            assert_eq!(streams_within(&stale, zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
        }
        // Case 2: 26 chained 9-byte headers + 6 zeros + nonfinal 128 KiB raw block at EOF.
        // Input + output across 26 probes is ~6.8 MiB > 6,295,344 allowed -> TooLarge.
        let mut raw_eof = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x38, 0x30, 0x00, 0x00].repeat(26);
        raw_eof.extend_from_slice(&[0u8; 6]);
        raw_eof.extend_from_slice(&[0x00, 0x00, 0x10]);
        raw_eof.resize(raw_eof.len() + 131_072, 0);
        for threads in [1, 4] {
            assert_eq!(streams_within(&raw_eof, zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge));
        }
    }

    /// Failed xz blocks that decode multiple LZMA2 chunks before failing inside `Lzma2Decoder`
    /// count the consumed chunk input bytes against `walked` (council r19, Astra E1), and
    /// rejected complete block headers count their header bytes against `walked` (council r20,
    /// Astra E2).
    #[cfg(feature = "xz")]
    #[test]
    fn xz_lzma2_chunks_count_walked() {
        // Valid xz stream header + block header + 2 uncompressed LZMA2 chunks of 1024 bytes each +
        // truncated LZMA chunk header (control=0xe0, missing remaining header bytes).
        let mut unit = vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0, 0];
        unit.extend_from_slice(&crc32(&[&[0, 0]]).to_le_bytes());
        let block = [2, 0, 0x21, 1, 0, 0, 0, 0];
        unit.extend_from_slice(&block);
        unit.extend_from_slice(&crc32(&[&block]).to_le_bytes());
        for _ in 0..2 {
            // Uncompressed LZMA2 chunk: control=1 (reset dict), size-1 = 1023 (0x03, 0xff).
            unit.extend_from_slice(&[1, 0x03, 0xff]);
            unit.extend_from_slice(&[0x55u8; 1024]);
        }
        unit.push(0xe0); // truncated LZMA chunk
        let mut read = 0usize;
        let mut out = Vec::new();
        let mut hit = 0u8;
        assert!(ndelta_xz::decode_into(&unit, MAX_XZ_PLAIN, &mut hit, &mut out, &mut read).is_none());
        assert_eq!(hit, 0);
        assert!(read >= 2048, "expected LZMA2 chunk bytes in read, got {read}");

        // 6,000 x 13-byte valid xz stream headers + `0xff` (1024-byte block header) = 78,000 B:
        // >5,900 probes each CRC 1,020 bytes (> 6 MiB > 5,442,304 allowed) -> TooLarge.
        let mut hdr = vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0, 0];
        hdr.extend_from_slice(&crc32(&[&[0, 0]]).to_le_bytes());
        hdr.push(0xff);
        let data = hdr.repeat(6_000);
        let xscan = Scan { xz: true, ..Scan::default() };
        for threads in [1, 4] {
            assert_eq!(streams_within(&data, xscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge));
        }
    }

    /// Failed zstd compressed-block probes that zero output scratch before failing on the first
    /// sequence must charge the initialized output scratch (excluding `WILD` slack) to the scan
    /// walk budget (council r21, Astra E2).
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_failed_probe_output_scratch_counts_walked() {
        // Exact 17-byte probe from council r21 Astra E2: 128 KiB window, 0 literals, 4,096
        // sequences with three RLE tables (symbol 0) that fail immediately on repeat offset 4
        // after zeroing 131,072 + WILD output bytes.
        let probe = [0x28u8, 0xb5, 0x2f, 0xfd, 0x00, 0x38, 0x45, 0x00, 0x00, 0x00, 0x90, 0x00, 0x54, 0x00, 0x00, 0x00, 0x01];
        let (mut oom, mut read, mut out) = (false, 0, Vec::new());
        assert_eq!(
            ndelta_zstd::decode_frame_walked(&probe, (1 << 20, 1 << 20), &mut out, (&mut oom, &mut read)),
            Err(ndelta_zstd::Error::Corrupt)
        );
        assert!(!oom);
        assert_eq!(out.len(), 0);
        assert_eq!(read, probe.len() + 131_072);

        let zscan = Scan { zstd: true, ..Scan::default() };
        // 31 repeats charge 31 * 131,089 = 4,063,759 <= 4,202,736 -> Ok(0).
        let below = probe.repeat(31);
        // 40 repeats charge 40 * 131,089 = 5,243,560 > 4,205,184 -> Err(Error::TooLarge).
        let above = probe.repeat(40);
        for threads in [1, 4] {
            assert_eq!(streams_within(&below, zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
            assert_eq!(streams_within(&above, zscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge));
        }
    }
}
