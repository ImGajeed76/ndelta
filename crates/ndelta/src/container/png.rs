//! PNG images: the IDAT chunks that hold one zlib stream between them, and the chunk sizes the
//! decoder frames the rebuilt stream with again.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;
use crate::grow::Grow;

fn u32_be(data: &[u8], i: usize) -> Option<usize> {
    #[cfg(any(all(test, feature = "std"), ndelta_research))]
    count_idat_step(data);
    usize::try_from(u32::from_be_bytes(*data.get(i..)?.first_chunk()?)).ok()
}

/// The IDAT chunks of a PNG from the one whose type is at `i` on: where they end, the sizes of
/// their data and the data joined (a zlib stream).
#[inline(never)]
pub(super) fn idat_chunks(data: &[u8], i: usize) -> Option<(usize, Vec<usize>, Vec<u8>)> {
    let mut at = i.checked_sub(4)?;
    if u32_be(data, at)? < 2 || !data.get(i + 4..i + 6).is_some_and(|h| zlib_header(h[0], h[1])) {
        return None;
    }
    let mut spans = Vec::new();
    while data.get(at + 4..at + 8) == Some(b"IDAT") {
        let len = u32_be(data, at)?;
        let end = (at + 8).checked_add(len)?;
        data.get(at + 8..end)?;
        #[allow(clippy::disallowed_methods)] // one a chunk of 12 bytes at least
        spans.push((at + 8, len));
        at = end.checked_add(4).filter(|&e| e <= data.len())?;
    }
    #[allow(clippy::disallowed_methods)] // the chunks' bytes, of the data held
    let mut joined = Vec::with_capacity(spans.iter().map(|s| s.1).sum());
    for &(from, len) in &spans {
        #[allow(clippy::disallowed_methods)] // within its room: the chunks' bytes
        joined.extend_from_slice(&data[from..from + len]);
    }
    Some((at, spans.into_iter().map(|s| s.1).collect(), joined))
}

/// No chunk: the end of a chain, or (as a total) a chain that a cut-off chunk ends.
pub(super) const NO_CHUNK: usize = usize::MAX;

/// A complete IDAT chunk of the data a scan reads (its CRC within the data).
#[derive(Clone, Copy)]
pub(super) struct Chunk {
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
    pub(super) next: usize,
}

/// The IDAT chunks of the data a scan reads, found in one pass with what each chain from them
/// holds, so that the PNG stream at each candidate costs no walk of its chunks: chains of many
/// chunks, each a candidate, took the scan quadratic time and memory (a few KiB of chunks of
/// two bytes, gigabytes in all).
pub(super) struct Idat {
    /// In order of `at`.
    pub(super) chunks: Vec<Chunk>,
}

impl Idat {
    /// `None` where the chunks are more than a `Vec` holds: an IDAT chunk
    /// is 8 bytes of data at least, 20 bytes in the list on 32-bit targets, and 512 MiB of them
    /// asked for 2.5 GiB ("capacity overflow"; council round 14, Neon L5).
    #[inline(never)]
    pub(super) fn new(data: &[u8]) -> Option<Self> {
        let mut chunks = Vec::new();
        let mut from = 4;
        // The text `IDAT` does not overlap itself: each found is one past the last.
        while let Some(found) = data.get(from..).and_then(|rest| ndelta_memmem::find(rest, b"IDAT")) {
            let at = from + found;
            from = at + 4;
            if let Some(len) = u32_be(data, at - 4)
                && let Some(end) = (at + 8).checked_add(len).filter(|&end| end <= data.len())
            {
                // One a chunk found: past what a `Vec` holds (32-bit targets) none.
                chunks.grown(Chunk { at, len, total: len, end, next: NO_CHUNK }).ok()?;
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
        Some(Self { chunks })
    }

    /// The chunk whose type is at `i`.
    pub(super) fn find(&self, i: usize) -> Option<usize> {
        find(&self.chunks, i)
    }
}

/// The chunks [`Idat::new`] finds in `data`, counted.
pub(super) fn idat_count(data: &[u8]) -> usize {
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
pub(super) struct Joined {
    /// The chunk of the chain met last ([`NO_CHUNK`]: none yet).
    at: usize,
    bytes: Vec<u8>,
}

impl Joined {
    pub(super) const NEW: Self = Self { at: NO_CHUNK, bytes: Vec::new() };

    /// The data of the chain from chunk `k` joined (`k` never less than before), adding bytes
    /// copied to `walked`.
    #[inline(never)]
    fn of(&mut self, data: &[u8], idat: &Idat, k: usize, walked: &mut usize) -> &[u8] {
        let chunks = &idat.chunks;
        let mut kept = self.at;
        while kept < k {
            kept = chunks[kept].next;
        }
        if kept != k {
            if kept == NO_CHUNK {
                self.bytes = Vec::new();
            }
            #[allow(clippy::disallowed_methods)] // a chain's chunks, bytes of the data held
            let mut bytes = Vec::with_capacity(chunks[k].total);
            let mut m = k;
            while m != NO_CHUNK {
                #[cfg(any(all(test, feature = "std"), ndelta_research))]
                count_idat_step(data);
                while kept < m {
                    kept = chunks[kept].next;
                }
                // A chain going on with the one kept: its bytes from there.
                if kept == m {
                    #[allow(clippy::disallowed_methods)] // within its room: a chain's chunks
                    bytes.extend_from_slice(&self.bytes[self.bytes.len() - chunks[m].total..]);
                    break;
                }
                let c = &chunks[m];
                #[allow(clippy::disallowed_methods)] // within its room: a chain's chunks
                bytes.extend_from_slice(&data[c.at + 4..][..c.len]);
                m = c.next;
            }
            *walked = walked.saturating_add(bytes.len());
            self.bytes = bytes;
        }
        self.at = k;
        &self.bytes[self.bytes.len() - chunks[k].total..]
    }
}

/// The PNG stream whose first IDAT chunk's type is at `i`, if one of at most `limit` bytes of
/// plain text is there, and where the scan goes on after it; `joined` keeps the chain joined
/// for the scan's next candidates (none: a scan ahead on threads).
pub(super) fn png_stream_at(data: &[u8], i: usize, limit: usize, idat: &Idat, joined: Option<&mut Joined>, (hit, walked): (&mut u8, &mut usize)) -> Option<(Stream, usize)> {
    let k = idat.find(i)?;
    let c = idat.chunks[k];
    if c.len < 2 || !zlib_header(data[i + 4], data[i + 5]) || c.total == NO_CHUNK || c.total < 6 + MIN_STREAM {
        return None;
    }
    let mut own = Joined::NEW;
    let zlib = if c.next == NO_CHUNK { &data[i + 4..][..c.len] } else { joined.unwrap_or(&mut own).of(data, idat, k, walked) };
    let (len, plain) = inflate_walked(&zlib[2..], limit, None, (hit, walked))?;
    let stream = Stream { start: i - 4, len: c.end - (i - 4), plain, kind: Kind::Png, name: None, pdf: false, scanned: i..c.end };
    (len + 6 == zlib.len()).then_some((stream, c.end))
}

/// The CRC-32 of PNG chunks (ISO 3309), a byte at a time.
pub(super) fn crc32(parts: &[&[u8]]) -> u32 {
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
pub(super) fn adler32(data: &[u8]) -> u32 {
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

/// IDAT chunk sizes: all but the last the same (as PNG writers make them), or each listed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum IdatSizes {
    Uniform { count: usize, size: usize, last: usize },
    Listed(Vec<usize>),
}

impl IdatSizes {
    pub(super) fn count(&self) -> usize {
        match self {
            Self::Uniform { count, .. } => *count,
            Self::Listed(sizes) => sizes.len(),
        }
    }

    /// The sizes' sum, if it fits (without going through a uniform list's sizes).
    pub(super) fn total(&self) -> Option<usize> {
        match self {
            Self::Uniform { count, size, last } => (count - 1).checked_mul(*size)?.checked_add(*last),
            Self::Listed(sizes) => sizes.iter().try_fold(0usize, |sum, &n| sum.checked_add(n)),
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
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
#[allow(clippy::disallowed_methods)] // within the room reserved exactly below: the chunks' framing and `zlib`
pub(super) fn idat_frame(zlib: &[u8], sizes: &IdatSizes) -> Option<Vec<u8>> {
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
pub(super) fn write_idat_sizes(out: &mut Vec<u8>, sizes: &[usize]) {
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
pub(super) fn read_idat_sizes(data: &[u8], pos: &mut usize, max_count: usize) -> Result<IdatSizes, Error> {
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
    // Grown as the collect grew them (the same capacities), within what a `Vec` holds (32-bit
    // targets: 2^28 sizes in 256 MiB doubled to 2 GiB and panicked; council round 14 sweep).
    let mut sizes = Vec::new();
    for _ in 0..count {
        sizes.grown(read_usize(data, pos)?)?;
    }
    Ok(IdatSizes::Listed(sizes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` IDAT chunks of no data, each 8 bytes and a CRC (the shortest a chunk can repeat).
    fn empty_chunks(n: usize) -> Vec<u8> {
        let mut data = b"\0\0\0\0IDAT".repeat(n);
        data.extend_from_slice(&[0; 4]);
        data
    }

    /// Every growth of the chunk index and of listed sizes failed in turn, as on 32-bit targets
    /// out of room: no index (the scan's `TooLarge`), the sizes too large; never other chunks or
    /// sizes (C22: by type, the predicates before each push deleted).
    #[cfg(feature = "std")]
    #[test]
    fn failed_growths_give_no_index_or_too_large_sizes() {
        use crate::grow::faults;
        let data = empty_chunks(40);
        let whole = Idat::new(&data).map(|i| i.chunks.len());
        assert_eq!(whole, Some(40));
        let sizes = [7usize, 3, 9, 1, 12, 5];
        let mut listed = Vec::new();
        write_idat_sizes(&mut listed, &sizes);
        for k in 0..8 {
            faults::fail(k);
            assert_eq!(Idat::new(&data).map(|i| i.chunks.len()), None, "growth {k}");
            faults::fail(k);
            let read = read_idat_sizes(&listed, &mut 0, 100).map(|s| s.iter().collect::<Vec<_>>());
            faults::fail(usize::MAX);
            assert_eq!(read, if k < sizes.len() { Err(Error::TooLarge) } else { Ok(sizes.to_vec()) }, "growth {k}");
        }
    }

    /// Listed sizes past what a `Vec` holds are too large (32-bit targets: 2^28 + 1 one-byte
    /// sizes doubled to 2 GiB and panicked with "capacity overflow"; council round 14 sweep).
    /// About 1.1 GB: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1.1 GB: run alone"]
    fn listed_sizes_past_what_a_vec_holds_are_too_large() {
        let count = (1usize << 28) + 1;
        let mut data = alloc::vec![0u8; count + 8];
        data[..5].copy_from_slice(&[0x82, 0x80, 0x80, 0x80, 0x02]);
        assert!(matches!(read_idat_sizes(&data, &mut 0, usize::MAX), Err(Error::TooLarge)));
    }

    /// Listed sizes are read back in order, in the capacities a collect gave them.
    #[test]
    fn listed_sizes_are_read() {
        let mut data = Vec::new();
        write_varint(&mut data, 5 << 1);
        for v in [3u64, 0, 200, 70_000, 1] {
            write_varint(&mut data, v);
        }
        let mut pos = 0;
        let Ok(IdatSizes::Listed(sizes)) = read_idat_sizes(&data, &mut pos, 100) else { panic!("listed") };
        assert_eq!((sizes, pos), (alloc::vec![3, 0, 200, 70_000, 1], data.len()));
    }

    #[test]
    fn chunks_of_8_bytes_are_listed() {
        assert_eq!(Idat::new(&empty_chunks(1000)).map(|idat| idat.chunks.len()), Some(1000));
    }

    /// Chunks past what a `Vec` holds are refused (32-bit targets: 2^26 + 1 chunks in 512 MiB,
    /// 20 bytes each, doubled to 2.5 GiB and panicked with "capacity overflow"; council round 14,
    /// Neon L5). About 1.8 GB: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1.8 GB: run alone"]
    fn chunks_past_what_a_vec_holds_are_refused() {
        assert!(Idat::new(&empty_chunks((1 << 26) + 1)).is_none());
    }

    /// Overlapping rejected PNG `IDAT` heads converging onto a shared tail charge the bytes
    /// `Joined::of` copies against `walked` so scans fail with `TooLarge` instead of doing
    /// quadratic copying (council r19, Astra A6).
    #[test]
    fn converging_rejected_png_idat_heads_count_walked() {
        let make = |heads: usize, tail_len: usize| {
            let tail_pos = heads * 12;
            let mut data = Vec::with_capacity(tail_pos + tail_len + 12);
            for j in 0..heads {
                let at = j * 12 + 4;
                let len = u32::try_from(tail_pos - (at + 8)).expect("fits u32");
                data.extend_from_slice(&len.to_be_bytes());
                data.extend_from_slice(b"IDAT");
                // Valid zlib header (0x78, 0x01) + invalid deflate block type 3 (0x06) so inflate
                // rejects immediately after `Joined::of` copies the full chain.
                data.extend_from_slice(&[0x78, 0x01, 0x06, 0x00]);
            }
            data.extend_from_slice(&u32::try_from(tail_len).expect("fits u32").to_be_bytes());
            data.extend_from_slice(b"IDAT");
            data.extend(core::iter::repeat_n(0u8, tail_len + 4));
            data
        };
        let pscan = Scan { png: true, ..Scan::default() };
        // Few heads stay within the walk budget.
        let small = make(4, 16_384);
        assert_eq!(streams_within(&small, pscan, 1, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
        // 200 heads * 64 KiB tail (~13 MiB copied) > most_walked (~5.1 MiB) -> TooLarge on T1 & T4.
        let large = make(200, 65_536);
        for threads in [1, 4] {
            assert_eq!(streams_within(&large, pscan, threads, None, &[], usize::MAX).map(|s| s.len()), Err(Error::TooLarge), "{threads} threads");
        }
    }
}
