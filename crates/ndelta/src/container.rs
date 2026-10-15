//! Compressed containers: gzip members and zip entries are deltas of their contents.
//!
//! A small change inside a deflate stream changes its compressed bytes from there on, so the
//! raw bytes of two versions of a `.tar.gz`, `.jar` or `.apk` have little in common. Both
//! sides inflate every deflate stream they find in the base and append the plain texts to it.
//! The new data's streams that the base does not hold verbatim are replaced by their plain
//! text, plus what it takes to deflate them again to exactly the same bytes: the corrections
//! of preflate (Dirk Steinke's preflate, in Microsoft's Rust port `preflate-rs`), which
//! predicts the choices of zlib-like encoders and records where the stream differs. The
//! expanded new data is then an ordinary delta against the expanded base. Streams preflate
//! cannot reproduce, and those the base holds verbatim, stay as they are.
//!
//! DEX files among the streams (the code of an `.apk`): each expanded new one is paired with a
//! base one, whose plain text in the expanded base is rewritten into the new one's numbering
//! ([`crate::dex`]); the maps go in front, in the filter layer (filter 4).

use crate::{Error, Options, read_varint, write_varint};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};
use preflate_rs::{PreflateConfig, preflate_whole_deflate_stream, recreate_whole_deflate_stream};

/// First byte of a container delta (version 1 of this layer); an ordinary delta follows its
/// header.
pub(crate) const CONTAINER_BYTE: u8 = 0x43;
/// Deflate streams shorter than this stay as they are.
const MIN_STREAM: usize = 32;
/// Inflating stops at this much plain text per stream, and at `MAX_PLAIN` over all of them,
/// so that a hostile base cannot make the decoder inflate without end.
const MAX_STREAM_PLAIN: usize = 256 << 20;
const MAX_PLAIN: usize = 1 << 30;

/// A deflate stream in the data: where its compressed bytes are, and its plain text.
struct Stream {
    start: usize,
    len: usize,
    plain: Vec<u8>,
}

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

/// Finds the gzip (`1f 8b 08`) and zip local header (`PK 03 04`) signatures in order, each
/// with a vectorized substring search that runs at most once over every byte.
struct Signatures<'a> {
    data: &'a [u8],
    next: [Option<usize>; 2],
}

const SIGNATURES: [&[u8]; 2] = [&[0x1f, 0x8b, 8], b"PK\x03\x04"];

impl<'a> Signatures<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: SIGNATURES.map(|s| memchr::memmem::find(data, s)),
        }
    }

    /// The first signature at or after `from`.
    fn at_or_after(&mut self, from: usize) -> Option<usize> {
        for (next, signature) in self.next.iter_mut().zip(SIGNATURES) {
            if let Some(at) = *next
                && at < from
            {
                *next = memchr::memmem::find(self.data.get(from..)?, signature).map(|p| from + p);
            }
        }
        self.next.iter().flatten().min().copied()
    }
}

/// Inflates the raw deflate stream at the start of `data`: the bytes it takes and its plain
/// text, if it is a complete stream of at most `limit` bytes of plain text.
fn inflate(data: &[u8], limit: usize) -> Option<(usize, Vec<u8>)> {
    let mut state = DecompressorOxide::new();
    let mut out = vec![0; (1 << 16).min(limit.max(1))];
    let (mut read, mut written) = (0, 0);
    loop {
        let (status, used, made) = decompress(
            &mut state,
            &data[read..],
            &mut out,
            written,
            inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        read += used;
        written += made;
        match status {
            TINFLStatus::Done => {
                out.truncate(written);
                out.shrink_to_fit();
                return Some((read, out));
            }
            TINFLStatus::HasMoreOutput if out.len() < limit => {
                out.resize((out.len() * 2).min(limit), 0);
            }
            _ => return None,
        }
    }
}

/// The deflate streams of `data`, found by the same scan on both sides.
fn streams(data: &[u8]) -> Vec<Stream> {
    let mut found = Vec::new();
    let mut total = 0;
    let mut signatures = Signatures::new(data);
    let mut i = 0;
    while i < data.len() && total < MAX_PLAIN {
        let Some(next) = signatures.at_or_after(i) else {
            break;
        };
        i = next;
        if let Some(start) = deflate_start(data, i)
            && let Some((len, plain)) =
                inflate(&data[start..], MAX_STREAM_PLAIN.min(MAX_PLAIN - total))
            && len >= MIN_STREAM
        {
            total += plain.len();
            found.push(Stream { start, len, plain });
            i = start + len;
            continue;
        }
        i += 1;
    }
    found
}

/// The base with the plain texts of its deflate `streams` appended, and where each one went.
fn expanded(base: &[u8], streams: &[Stream]) -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
    let plain: usize = streams.iter().map(|s| s.plain.len()).sum();
    let mut out = Vec::with_capacity(base.len() + plain);
    out.extend_from_slice(base);
    let ranges = streams
        .iter()
        .map(|s| {
            let at = out.len();
            out.extend_from_slice(&s.plain);
            at..out.len()
        })
        .collect();
    (out, ranges)
}

/// Filter 4's maps of one base stream: its index and the maps' bytes.
pub(crate) type DexTable<'a> = (usize, &'a [u8]);

/// A DEX remapping in the expanded base: the index of a base stream and its maps.
type DexPair = (usize, crate::dex::Maps);

/// Pairs the DEX files among `new` streams with those of the base (`base_streams`), the
/// closest in size first, and returns the maps of those whose numbering changed, by base
/// stream index.
fn dex_pairs(base_streams: &[Stream], new: &[&[u8]], threads: usize) -> Vec<DexPair> {
    let mut free: Vec<usize> = (0..base_streams.len())
        .filter(|&k| crate::dex::is_dex(&base_streams[k].plain))
        .collect();
    let mut wanted: Vec<&[u8]> = new
        .iter()
        .copied()
        .filter(|p| crate::dex::is_dex(p))
        .collect();
    // The largest first: they have the most to gain.
    wanted.sort_by_key(|p| std::cmp::Reverse(p.len()));
    let mut pairs = Vec::new();
    for plain in wanted {
        let Some(at) = (0..free.len())
            .min_by_key(|&j| base_streams[free[j]].plain.len().abs_diff(plain.len()))
        else {
            break;
        };
        pairs.push((free.swap_remove(at), plain));
    }
    let maps = parallel_map(&pairs, threads, |&(k, plain)| {
        crate::dex::maps(&base_streams[k].plain, plain).filter(|m| !m.is_identity())
    });
    let mut found: Vec<DexPair> = pairs
        .iter()
        .zip(maps)
        .filter_map(|(&(k, _), maps)| Some((k, maps?)))
        .collect();
    found.sort_unstable_by_key(|&(k, _)| k);
    found
}

fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// A container delta of `new` against `base`, if `new` holds deflate streams worth
/// expanding.
pub(crate) fn encode(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    let found = streams(new);
    if found.is_empty() {
        return None;
    }
    let base_streams = streams(base);
    let verbatim: std::collections::HashSet<(usize, u64)> = base_streams
        .iter()
        .map(|s| (s.len, hash(&base[s.start..s.start + s.len])))
        .collect();
    let config = PreflateConfig {
        plain_text_limit: MAX_STREAM_PLAIN,
        ..PreflateConfig::default()
    };
    let changed: Vec<&Stream> = found
        .iter()
        .filter(|s| !verbatim.contains(&(s.len, hash(&new[s.start..s.start + s.len]))))
        .collect();
    let analysed = parallel_map(&changed, options.thread_count(), |s| {
        let compressed = &new[s.start..s.start + s.len];
        // preflate asserts on some inputs it cannot handle; such a stream stays as it is.
        let (result, plain) =
            std::panic::catch_unwind(|| preflate_whole_deflate_stream(compressed, &config))
                .ok()?
                .ok()?;
        (result.compressed_size == s.len && plain.text() == s.plain.as_slice())
            .then_some(result.corrections)
    });
    let mut body = Vec::with_capacity(new.len());
    let mut corrections = Vec::new();
    let mut manifest = Vec::new();
    let mut raw_from = 0;
    let mut plains: Vec<&[u8]> = Vec::new();
    for (s, these) in changed.iter().zip(analysed) {
        let Some(these) = these else { continue };
        plains.push(&s.plain);
        body.extend_from_slice(&new[raw_from..s.start]);
        body.extend_from_slice(&s.plain);
        manifest.push((s.start - raw_from, s.plain.len(), these.len()));
        corrections.extend_from_slice(&these);
        raw_from = s.start + s.len;
    }
    if manifest.is_empty() {
        return None;
    }
    body.extend_from_slice(&new[raw_from..]);
    body.extend_from_slice(&corrections);
    let (mut base_plain, ranges) = expanded(base, &base_streams);
    let pairs = dex_pairs(&base_streams, &plains, options.thread_count());
    let mut out = Vec::new();
    if !pairs.is_empty() {
        out.push(crate::filter::FILTER_BYTE);
        write_varint(&mut out, crate::filter::CONTAINER_DEX);
        write_varint(&mut out, pairs.len() as u64);
        let mut last = 0;
        for (k, maps) in &pairs {
            let range = ranges[*k].clone();
            let remapped = crate::dex::remap(&base_plain[range.clone()], maps);
            base_plain[range].copy_from_slice(&remapped);
            let mut table = Vec::new();
            crate::dex::write_maps(maps, &mut table);
            write_varint(&mut out, (k - last) as u64);
            write_varint(&mut out, table.len() as u64);
            out.extend_from_slice(&table);
            last = k + 1;
        }
    }
    let inner = crate::encode_with(&base_plain, &body, options.containers(false));
    out.push(CONTAINER_BYTE);
    write_varint(&mut out, new.len() as u64);
    write_varint(&mut out, manifest.len() as u64);
    for (gap, plain, corrections) in manifest {
        write_varint(&mut out, gap as u64);
        write_varint(&mut out, plain as u64);
        write_varint(&mut out, corrections as u64);
    }
    out.extend_from_slice(&inner);
    Some(out)
}

/// `f` of each item, in order, on up to `threads` threads taking the next item as they finish
/// one (the items' costs differ a lot).
fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let threads = threads.min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        mine.push((i, f(item)));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_default())
            .collect()
    });
    done.sort_unstable_by_key(|&(i, _)| i);
    done.into_iter().map(|(_, r)| r).collect()
}

fn read_usize(data: &[u8], pos: &mut usize) -> Result<usize, Error> {
    let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
    usize::try_from(value).map_err(|_| Error::Corrupt)
}

/// The length of the data a container delta (after its first byte) rebuilds.
pub(crate) fn decoded_len(delta: &[u8]) -> Result<usize, Error> {
    read_usize(delta, &mut 0)
}

/// The DEX maps of filter 4 (after the filter number): the base streams they remap, by index
/// among the base's streams, with their maps; and the container delta after them.
pub(crate) fn split_dex(delta: &[u8]) -> Result<(Vec<DexTable<'_>>, &[u8]), Error> {
    let mut pos = 0;
    let count = read_usize(delta, &mut pos)?;
    let mut pairs = Vec::new();
    let mut next = 0usize;
    for _ in 0..count {
        let k = next
            .checked_add(read_usize(delta, &mut pos)?)
            .ok_or(Error::Corrupt)?;
        let len = read_usize(delta, &mut pos)?;
        let end = pos.checked_add(len).ok_or(Error::Corrupt)?;
        pairs.push((k, delta.get(pos..end).ok_or(Error::Truncated)?));
        pos = end;
        next = k.checked_add(1).ok_or(Error::Corrupt)?;
    }
    match delta.get(pos..) {
        Some([CONTAINER_BYTE, rest @ ..]) => Ok((pairs, rest)),
        _ => Err(Error::Corrupt),
    }
}

/// Rebuilds the new data from a container delta (after its first byte); `dex` lists the base
/// streams to remap first, with their maps (filter 4).
pub(crate) fn decode(
    base: &[u8],
    delta: &[u8],
    limit: usize,
    dex: &[DexTable<'_>],
) -> Result<Vec<u8>, Error> {
    let mut pos = 0;
    let new_len = read_usize(delta, &mut pos)?;
    if new_len > limit {
        return Err(Error::TooLarge);
    }
    let count = read_usize(delta, &mut pos)?;
    let mut manifest = Vec::new();
    for _ in 0..count {
        let gap = read_usize(delta, &mut pos)?;
        let plain = read_usize(delta, &mut pos)?;
        let corrections = read_usize(delta, &mut pos)?;
        manifest.push((gap, plain, corrections));
        if pos > delta.len() {
            return Err(Error::Truncated);
        }
    }
    let base_streams = streams(base);
    let (mut base_plain, ranges) = expanded(base, &base_streams);
    for &(k, table) in dex {
        let range = ranges.get(k).ok_or(Error::Corrupt)?.clone();
        let maps = crate::dex::read_maps(table, &base_plain[range.clone()])?;
        let remapped = crate::dex::remap(&base_plain[range.clone()], &maps);
        base_plain[range].copy_from_slice(&remapped);
    }
    let body = crate::decode_with_limit(
        &base_plain,
        &delta[pos..],
        MAX_PLAIN.saturating_add(new_len),
    )?;
    let corrections_len = manifest
        .iter()
        .try_fold(0usize, |sum, m| sum.checked_add(m.2))
        .ok_or(Error::Corrupt)?;
    let split = body
        .len()
        .checked_sub(corrections_len)
        .ok_or(Error::Corrupt)?;
    let (text, mut corrections) = body.split_at(split);
    let mut pieces = Vec::with_capacity(manifest.len());
    let mut at = 0usize;
    for (gap, plain, correction) in manifest {
        let raw = text
            .get(at..at.checked_add(gap).ok_or(Error::Corrupt)?)
            .ok_or(Error::Corrupt)?;
        at += gap;
        let plain = text
            .get(at..at.checked_add(plain).ok_or(Error::Corrupt)?)
            .ok_or(Error::Corrupt)?;
        at += plain.len();
        let (these, rest) = corrections.split_at(correction);
        corrections = rest;
        pieces.push((raw, plain, these));
    }
    let streams = parallel_map(&pieces, crate::threads_available(), |&(_, plain, these)| {
        // Damaged corrections can trip preflate's assertions: a corrupt delta, not a crash.
        std::panic::catch_unwind(|| recreate_whole_deflate_stream(plain, these))
            .ok()
            .and_then(Result::ok)
    });
    let mut out = Vec::with_capacity(new_len);
    for ((raw, _, _), stream) in pieces.iter().zip(streams) {
        out.extend_from_slice(raw);
        out.extend_from_slice(&stream.ok_or(Error::Corrupt)?);
        if out.len() > new_len {
            return Err(Error::Corrupt);
        }
    }
    out.extend_from_slice(&text[at..]);
    if out.len() != new_len {
        return Err(Error::Corrupt);
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use miniz_oxide::deflate::compress_to_vec;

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

    fn gzip(plain: &[u8], level: u8) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&compress_to_vec(plain, level));
        out.extend_from_slice(&[0; 8]);
        out
    }

    fn zip_entry(name: &[u8], plain: &[u8]) -> Vec<u8> {
        let data = compress_to_vec(plain, 6);
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name);
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn gzip_contents_are_delta_coded() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        new[150_000] = b'#';
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let delta = crate::encode(&base, &target);
        let plain = crate::encode_with(&base, &target, crate::Options::default().containers(false));
        assert_eq!(delta[0], super::CONTAINER_BYTE);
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
        assert_eq!(delta[0], super::CONTAINER_BYTE);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    #[test]
    fn damaged_container_deltas_fail_cleanly() {
        let old = text(4, 30_000);
        let mut new = old.clone();
        new[20_000] = b'%';
        let (base, target) = (gzip(&old, 9), gzip(&new, 9));
        let delta = crate::encode(&base, &target);
        assert_eq!(delta[0], super::CONTAINER_BYTE);
        for i in 1..delta.len() {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = delta.clone();
                bad[i] ^= flip;
                if let Ok(out) = crate::decode(&base, &bad) {
                    assert_eq!(out.len(), crate::decoded_len(base.len(), &bad).unwrap());
                }
            }
            let _ = crate::decode(&base, &delta[..i]);
        }
    }
}
