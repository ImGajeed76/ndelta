//! Streaming encode and decode, for new data too large to hold in memory.
//!
//! A base up to `Limits::stream_window` bytes is indexed once, in full, before any new data is read,
//! so every window of the new data can copy from anywhere in it. A larger base is indexed a
//! window of it at a time, around where a sparse locator finds the new data's windows in it,
//! so the encoder reads only that part of the base (and the page cache holds it). The new
//! data is read window by window; each window becomes an independent segment, so memory stays
//! at the index plus a few windows. For a base too large for memory, pass a memory map of it.

use crate::prelude::*;

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, mpsc};

use crate::check::{self, CHECK_BYTE, CHECK_LEN};
use crate::codesign::Signing;
use crate::{
    DecodeOptions, Error, Options, encode, filter, layout_code, parallel, segmented_header,
    write_varint,
};

// Each streamed segment covers `2^Limits::stream_segment_log` bytes of new data: as in memory,
// enough windows to keep every thread busy, and each picks its own layout (in tests 1 MiB).
// New data shorter than two segments is not streamed: `encode_stream` codes it in memory.

fn invalid(e: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// Reads `buf` in full from a delta stream, mapping premature EOF (`Ok(0)`) to
/// [`Error::Truncated`] while leaving reader errors and writer errors untouched.
fn read_exact_delta(reader: &mut (impl Read + ?Sized), mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => return Err(invalid(Error::Truncated)),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A segment to decode: base cursor, layout, body, the length it rebuilds and the part of the
/// base it is decoded against.
type Segment<'a> = (usize, u64, Cow<'a, [u8]>, usize, core::ops::Range<usize>);

/// Where a stream decode reads its delta: a reader, or memory the program holds for this decode
/// only (a file it mapped), whose segment bodies are decoded where they are, not copied, and
/// whose parts read for the last time are given back ([`crate::set_input_release`]).
enum Source<'a, 'r> {
    Reader(&'r mut dyn Read),
    Mapped { all: &'a [u8], at: usize },
}

impl Read for Source<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Reader(reader) => reader.read(buf),
            Self::Mapped { all, at } => {
                let n = (&all[*at..]).read(buf)?;
                *at += n;
                Ok(n)
            }
        }
    }
}

impl<'a> Source<'a, '_> {
    /// Where the next byte is (of a mapped delta).
    fn at(&self) -> usize {
        match self {
            Self::Reader(_) => 0,
            Self::Mapped { at, .. } => *at,
        }
    }

    /// Whether the delta has no more bytes (a reader's next byte, if any, is lost).
    fn at_end(&mut self) -> io::Result<bool> {
        match self {
            Self::Reader(reader) => Ok(read_byte(*reader)?.is_none()),
            Self::Mapped { all, at } => Ok(*at == all.len()),
        }
    }

    /// The next `len` bytes, fewer only at the end ([`read_window`]).
    fn window(&mut self, len: usize) -> io::Result<Cow<'a, [u8]>> {
        match self {
            Self::Reader(reader) => read_window(reader, len).map(Cow::Owned),
            Self::Mapped { all, at } => {
                let from = *at;
                *at = all.len().min(from.saturating_add(len));
                Ok(Cow::Borrowed(&all[from..*at]))
            }
        }
    }

    /// The delta from `mark` (an earlier [`Source::at`]) to its end; of a reader, `read` (the bytes
    /// read since) and the rest.
    fn rest(&mut self, mark: usize, mut read: Vec<u8>) -> io::Result<Cow<'a, [u8]>> {
        match self {
            Self::Reader(reader) => {
                reader.read_to_end(&mut read)?;
                Ok(Cow::Owned(read))
            }
            Self::Mapped { all, at } => {
                *at = all.len();
                Ok(Cow::Borrowed(&all[mark..]))
            }
        }
    }
}

/// Bases up to [`crate::Limits::stream_window`] are indexed whole; larger ones a window this
/// large at a time, and at least `ROUNDS_PER_WINDOW` rounds of new data.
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

/// A locator samples the base at most every this many bytes, and each probe looks this far
/// for a sampled block. Denser sampling read every page of the base once more; on 20 GB zips
/// (-1 / -3 --stream) every 2.4 KB took 50.9 / 84.5 s for 12.85 / 4.31 MB, 64 KiB 45.5 / 72.6 s
/// for 11.88 / 4.31 MB, 256 KiB placed too few windows (40.0 / 28.0 MB).
const LOCATE_STEP: usize = 1 << 16;

/// Positions a locator keeps per block hash.
const LOCATE_WAYS: usize = 4;

/// Places in a window the locator looks from, and bytes it compares to accept a place.
const LOCATE_PROBES: usize = 8;
const LOCATE_CHECK: usize = 256;

/// Fewer distinct byte values than this make a block too common to place anything.
const LOCATE_DISTINCT: u32 = 8;

/// Blocks a thread of [`Locator::new`] hashes at least (64 MiB of base at the densest sampling):
/// bounds its threads by the base, whatever count was asked for.
const LOCATE_PER_THREAD: usize = 1 << 10;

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

/// Enters block hash `h` at base position `pos` in `slots` ([`Locator`]) unless `LOCATE_WAYS`
/// of it come first in its run, or the run is longer than [`crate::PROBES`] (crafted blocks of
/// one slot: each insertion walked the run; C26, sweep W096).
fn enter(slots: &mut [(u64, u64)], h: u64, pos: usize) {
    let size = slots.len();
    let (mut at, mut same, mut walked) = (slot_of(h, size), 0, 0);
    while slots[at].1 != 0 && same < LOCATE_WAYS && walked < crate::PROBES {
        same += usize::from(slots[at].0 == h);
        at = (at + 1) & (size - 1);
        walked += 1;
    }
    if slots[at].1 == 0 {
        slots[at] = (h, pos as u64 + 1);
    }
}

impl<'a> Locator<'a> {
    #[allow(clippy::disallowed_methods)] // two slots a sampled block of the base: at most `LOCATE_SAMPLES` samples
    fn new(base: &'a [u8], threads: usize) -> Self {
        let step = (base.len() / LOCATE_SAMPLES).max(LOCATE_STEP);
        let count = base.len().saturating_sub(LOCATE_LEN) / step + 1;
        let size = (2 * count).next_power_of_two();
        let chunk = count.div_ceil(crate::sync::threads_for(threads, count, LOCATE_PER_THREAD));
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
            enter(&mut slots, h, pos);
        }
        Self { base, step, slots }
    }

    /// Where `window` starts in the base: as its first probe finds it (from the first place
    /// whose sampled block matches `LOCATE_CHECK` bytes), and as most of its probes do, the
    /// one nearest `expected` among equals (a window may span an insertion).
    #[allow(clippy::disallowed_methods)] // at most `LOCATE_PROBES`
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
                // At most `PROBES` slots (C26, sweep W097).
                for _ in 0..crate::PROBES {
                    if self.slots[at].1 == 0 {
                        break;
                    }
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


/// The new data as read so far: where reading has got to, and the segments read but not yet
/// coded (where each starts, its bytes). New data already in memory (`whole`) is read from
/// there, not from `new`.
struct Reader<'r, 'w, R: Read> {
    new: &'r mut R,
    whole: Option<&'w [u8]>,
    start: usize,
    total: usize,
    segment: usize,
    /// Of new data in memory, the bytes there, not copies (8 workers held 2 x 8 segments of
    /// 8 MiB copied).
    pending: VecDeque<(usize, Cow<'w, [u8]>)>,
}

impl<'w, R: Read> Reader<'_, 'w, R> {
    /// Reads segments until new position `at` has been read or the stream has ended.
    fn fill_past(&mut self, at: usize) -> io::Result<()> {
        while self.start <= at && self.start < self.total {
            let count = self.pending.len() + 1;
            self.fill(count)?;
        }
        Ok(())
    }

    /// Reads segments until `count` are pending or the stream has ended.
    #[allow(clippy::disallowed_methods)] // one a window a worker
    fn fill(&mut self, count: usize) -> io::Result<()> {
        while self.pending.len() < count && self.start < self.total {
            let want = self.segment.min(self.total - self.start);
            let window = match self.whole {
                Some(whole) => Cow::Borrowed(&whole[self.start..self.start + want]),
                None => Cow::Owned(read_window(self.new, want)?),
            };
            if window.len() != want {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.pending.push_back((self.start, window));
            self.start += want;
        }
        Ok(())
    }

    /// The pending segments up to the one that covers new position `end - 1`, joined (reading
    /// as many as that takes): of new data in memory, the bytes there rather than a copy (a
    /// changed entry of a 5 GB zip encoded in memory was copied whole, in a buffer grown to
    /// twice its size).
    #[allow(clippy::disallowed_methods)] // within its room: bytes of windows held
    fn take_until(&mut self, end: usize) -> io::Result<Cow<'w, [u8]>> {
        let from = self.pending.front().map_or(self.start, |p| p.0);
        let end = end.min(self.total);
        // Segments start at multiples of `segment`: at least one is taken, the last ending at
        // the first multiple from `end` on, or at the end of the data.
        let to = end
            .checked_next_multiple_of(self.segment)
            .unwrap_or(self.total)
            .max(from.saturating_add(self.segment))
            .min(self.total);
        if let Some(whole) = self.whole {
            while self.pending.front().is_some_and(|p| p.0 < to) {
                self.pending.pop_front();
            }
            self.start = self.start.max(to);
            return Ok(Cow::Borrowed(&whole[from..to]));
        }
        let mut out = Vec::with_capacity(to.saturating_sub(from));
        loop {
            if self.pending.is_empty() {
                self.fill(1)?;
            }
            let Some((at, window)) = self.pending.pop_front() else { break };
            out.extend_from_slice(&window);
            if at + window.len() >= end {
                break;
            }
        }
        Ok(Cow::Owned(out))
    }
}

/// A changed entry of a zip stream: the new positions its segments run over (`start` is the
/// first segment's, `end` the entry's end), where its local header is, and its counterpart's
/// local header and length in the base (header and data).
#[derive(Clone)]
struct Group {
    start: usize,
    end: usize,
    header: usize,
    base_header: usize,
    base_len: usize,
}

/// Walks the local headers of a zip stream as its segments arrive, and plans a [`Group`] for
/// each stored or deflated entry that differs from the one of its name in the base's central
/// directory.
/// Gives up at anything else than a local header where one should be (the central directory,
/// or not a zip at all).
struct Walker<'a> {
    base: &'a [u8],
    total: usize,
    by_name: HashMap<Vec<u8>, crate::zip::Entry>,
    /// The base's entries in directory order, for entries renamed (a version in the name).
    in_order: Vec<crate::zip::Entry>,
    /// Local headers walked so far.
    index: usize,
    /// Where the next local header should start; `None` once walking stopped.
    next: Option<usize>,
    /// A local header the segments read so far end in the middle of.
    waiting: Option<usize>,
    segment: usize,
    /// Plain text an expanded entry may have ([`crate::Limits::archive_max_plain`]).
    max_plain: u64,
    groups: VecDeque<Group>,
}

/// Archive entries are expanded only from this compressed size: below it, plain segments
/// lose little (in tests 4 KiB).
const ARCHIVE_MIN: u64 = if cfg!(test) { 1 << 12 } else { 1 << 20 };

// Plain text an expanded archive entry may have: [`crate::Limits::archive_max_plain`]; the group
// is coded in memory, at about 4 bytes per byte of plain text (both plain texts, then the
// in-memory delta of one against the other). Larger entries stay compressed until entries are
// expanded segment by segment.

impl<'a> Walker<'a> {
    fn new(base: &'a [u8], total: usize, options: Options) -> Self {
        let on = options.level > 0 && Options::layer(options.switch(crate::SW_CONTAINERS), options.tuned().level >= 2) && cfg!(feature = "containers");
        #[allow(unused_mut)] // 64-bit targets
        let mut in_order = if on { crate::zip::central_directory(base) } else { None }.unwrap_or_default();
        // Indexed by name where the map can be held, else no index (32-bit targets: past 29 M
        // records its buckets passed what one allocation holds and it panicked; C20 sweep N8).
        #[cfg(any(not(target_pointer_width = "64"), test))]
        let by_name = {
            let mut by_name: HashMap<Vec<u8>, crate::zip::Entry> = HashMap::new();
            if crate::grow::map_room(&mut by_name, in_order.len()).is_err() {
                in_order = Vec::new();
            }
            for e in &in_order {
                #[allow(clippy::disallowed_methods)] // within the room made
                by_name.insert(e.name.clone(), e.clone());
            }
            by_name
        };
        #[cfg(all(target_pointer_width = "64", not(test)))]
        let by_name: HashMap<Vec<u8>, crate::zip::Entry> = in_order.iter().map(|e| (e.name.clone(), e.clone())).collect();
        Self {
            base,
            total,
            in_order,
            index: 0,
            next: (!by_name.is_empty()).then_some(0),
            waiting: None,
            by_name,
            segment: 1 << options.lim().get(crate::limits::at::STREAM_SEGMENT_LOG),
            max_plain: options.lim().get_u64(crate::limits::at::ARCHIVE_MAX_PLAIN),
            groups: VecDeque::new(),
        }
    }

    #[allow(clippy::disallowed_methods)] // one a group of archive entries: fewer than the entries
    fn walk(&mut self, pending: &VecDeque<(usize, Cow<'_, [u8]>)>) {
        let (Some(&(first, _)), Some((last, window))) = (pending.front(), pending.back()) else { return };
        let end = last + window.len();
        self.waiting = None;
        while let Some(at) = self.next {
            if at < first {
                // Coded already (it was in a group's segments): nothing to plan.
                self.next = None;
                return;
            }
            if at >= end {
                return;
            }
            let Some(head) = gather(pending, at, crate::zip::LOCAL_FIXED) else {
                self.waiting = Some(at);
                return;
            };
            let Some(len) = crate::zip::local_header_len(&head) else {
                self.next = None;
                return;
            };
            if at.checked_add(len).is_none_or(|e| e > self.total) {
                self.next = None;
                return;
            }
            let Some(full) = gather(pending, at, len) else {
                self.waiting = Some(at);
                return;
            };
            let Some(entry) = crate::zip::local_entry(&full, at as u64) else {
                self.next = None;
                return;
            };
            let Some(data_end) = (at as u64)
                .checked_add(len as u64)
                .and_then(|n| n.checked_add(entry.compressed))
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&e| e > at && e <= self.total)
            else {
                self.next = None;
                return;
            };
            if let Some(group) = self.plan(&entry, at, data_end) {
                self.groups.push_back(group);
            }
            self.index += 1;
            self.next = Some(data_end);
            if data_end >= end {
                return;
            }
        }
    }

    /// How many of the pending segments a round of up to `jobs` (logical, [`crate::plan_jobs`])
    /// may take: none from the first one of a planned group, or from the one holding a header
    /// not yet read in full.
    fn round_size(&self, pending: &VecDeque<(usize, Cow<'_, [u8]>)>, jobs: usize) -> usize {
        let waiting = self.waiting.map_or(usize::MAX, |at| at / self.segment * self.segment);
        let limit = self.groups.front().map_or(usize::MAX, |g| g.start).min(waiting);
        pending.iter().take(jobs).take_while(|p| p.0 < limit).count()
    }

    /// The group for `entry` (local header at `at`, data ending at `data_end`), if it is a
    /// changed stored or deflated entry whose counterpart can be found. Stored ones too: coded
    /// in memory, the 1.7 GB kernel tar of a 20 GB stored zip takes 3.9 MB, in 8 MiB segments
    /// 4.3 MB.
    fn plan(&self, entry: &crate::zip::Entry, at: usize, data_end: usize) -> Option<Group> {
        // By name; else the base's entry at the same place in the directory (linux-7.2.tar
        // replaced by linux-7.3.tar). A stream's own directory comes last, too late to check
        // that the base's name is gone from it.
        let old = self.by_name.get(&entry.name).or_else(|| self.in_order.get(self.index))?;
        let changed = old.crc != entry.crc || old.compressed != entry.compressed;
        let fits = matches!(entry.method, 0 | 8) && matches!(old.method, 0 | 8) && entry.compressed >= ARCHIVE_MIN
            && entry.size <= self.max_plain && old.size <= self.max_plain;
        if !changed || !fits {
            return None;
        }
        let base_header = usize::try_from(old.header).ok()?;
        let base_head = crate::zip::local_header_len(self.base.get(base_header..)?)?;
        let base_len = base_head.checked_add(usize::try_from(old.compressed).ok()?)?;
        base_header.checked_add(base_len).is_some_and(|end| end <= self.base.len()).then_some(Group {
            start: at / self.segment * self.segment,
            end: data_end,
            header: at,
            base_header,
            base_len,
        })
    }
}

/// Whether streaming `new` would code a changed archive entry of it as a group: the walk of
/// [`Walker::walk`] over data already in memory.
pub(crate) fn plans_groups(base: &[u8], new: &[u8], options: Options) -> bool {
    let mut walker = Walker::new(base, new.len(), options);
    let mut at = 0;
    while walker.next.is_some() {
        let Some(len) = new.get(at..).and_then(crate::zip::local_header_len) else { return false };
        let Some(head_end) = at.checked_add(len) else { return false };
        let Some(entry) = new.get(at..head_end).and_then(|head| crate::zip::local_entry(head, at as u64)) else {
            return false;
        };
        let Some(data_end) = usize::try_from(entry.compressed)
            .ok()
            .and_then(|n| head_end.checked_add(n))
            .filter(|&e| e > at && e <= new.len())
        else {
            return false;
        };
        if walker.plan(&entry, at, data_end).is_some() {
            return true;
        }
        walker.index += 1;
        at = data_end;
    }
    false
}

/// `len` bytes of the pending segments from new position `at`, if they have been read.
#[allow(clippy::disallowed_methods)] // within its room: `len` bytes of windows held
fn gather(pending: &VecDeque<(usize, Cow<'_, [u8]>)>, at: usize, len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    for (start, window) in pending {
        let end = start + window.len();
        if end <= at + out.len() || *start > at + out.len() {
            continue;
        }
        let from = at + out.len() - start;
        let take = (len - out.len()).min(window.len() - from);
        out.extend_from_slice(&window[from..from + take]);
        if out.len() == len {
            return Some(out);
        }
    }
    None
}

/// The frame of an archive group: the segments `range` (new data from `first`) coded in memory
/// against the base around the entry's counterpart, with the archive layer allowed streams as
/// large as the entry. Returns the frame: its head (cursor, length and layout, segments, inner
/// layout), then its body (the base slice's length, then the delta).
#[allow(clippy::disallowed_methods)] // encoder: the group's delta, held, copied, and its frame
fn archive_group(base: &[u8], range: &[u8], first: usize, group: &Group, segment: usize, options: Options) -> Vec<u8> {
    // The base around the counterpart as far as the segments reach around the entry, so the
    // neighbouring entries they hold (in the same order) copy too.
    let before = group.header.saturating_sub(first);
    let after = first.saturating_add(range.len()).saturating_sub(group.end);
    let lo = group.base_header.saturating_sub(before.saturating_add(ARCHIVE_SLACK));
    let hi = group
        .base_header
        .saturating_add(group.base_len)
        .saturating_add(after)
        .saturating_add(ARCHIVE_SLACK)
        .min(base.len());
    let delta = crate::encode_one(&base[lo..hi], range, Options { big_streams: true, ..options });
    let mut body = Vec::with_capacity(delta.len() + 10);
    write_varint(&mut body, (hi - lo) as u64);
    body.extend_from_slice(&delta);
    let mut frame = Vec::with_capacity(30);
    write_varint(&mut frame, lo as u64);
    write_varint(&mut frame, ((body.len() as u64) << 2) | crate::LAYOUT_SEGMENTED);
    write_varint(&mut frame, range.len().div_ceil(segment) as u64);
    write_varint(&mut frame, crate::LAYOUT_SEGMENTED);
    frame.extend_from_slice(&body);
    frame
}

/// Notifies the coordinating thread if a worker unwinds so channel `recv()` cannot deadlock
/// while sibling workers (or the main thread) still hold a sender clone.
struct PanicGuard<'a, T>(&'a mpsc::Sender<Option<T>>);

impl<T> Drop for PanicGuard<'_, T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.send(None);
        }
    }
}

/// A stream worker: codes the segments it is sent until the queue closes; drops its spare
/// tables when told to.
fn work(queue: &Mutex<mpsc::Receiver<Work<'_>>>, done: &mpsc::Sender<Done>) {
    struct EncodeGuard<'a>(&'a mpsc::Sender<Done>);
    impl Drop for EncodeGuard<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let _ = self.0.send((0, None));
            }
        }
    }
    let _guard = EncodeGuard(done);
    let _large = encode::LargeSpares::on();
    loop {
        let job = match queue.lock() {
            Ok(queue) => queue.recv(),
            Err(_) => break,
        };
        let Ok(job) = job else { break };
        if !run_job(job, done) {
            break;
        }
    }
}

/// [`work`] on this thread for the jobs queued now, where there are no threads
/// ([`crate::sync::THREADS`]).
fn work_queued(queue: &Mutex<mpsc::Receiver<Work<'_>>>, done: &mpsc::Sender<Done>) {
    loop {
        let job = match queue.lock() {
            Ok(queue) => queue.try_recv(),
            Err(_) => break,
        };
        let Ok(job) = job else { break };
        if !run_job(job, done) {
            break;
        }
    }
}

/// Does a stream worker's job: codes a segment and sends it, or drops the spare tables and
/// waits at the barrier. Whether the results are still taken.
fn run_job(job: Work<'_>, done: &mpsc::Sender<Done>) -> bool {
    let (k, shared, window, offset, cursor) = match job {
        Work::Segment(job) => job,
        Work::Clear(barrier) => {
            encode::clear_spare();
            barrier.wait();
            return true;
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cursor = cursor.unwrap_or_else(|| shared.cursor_for(&window, offset));
        (cursor, shared.encode_segment(&window, offset, cursor))
    }));
    drop(shared);
    done.send((k, result.ok())).is_ok()
}

/// Has each of the `workers` drop its spare tables, and waits until all have.
fn clear_workers(jobs: &mpsc::Sender<Work<'_>>, workers: usize) -> io::Result<()> {
    // Without threads (or none started) this one is the worker.
    if !crate::sync::THREADS || workers == 0 {
        encode::clear_spare();
        return Ok(());
    }
    let barrier = Arc::new(std::sync::Barrier::new(workers + 1));
    for _ in 0..workers {
        jobs.send(Work::Clear(Arc::clone(&barrier))).map_err(|_| io::Error::other("stream worker stopped"))?;
    }
    barrier.wait();
    Ok(())
}

/// Base bytes an archive group's slice takes beyond the segments' reach on each side.
const ARCHIVE_SLACK: usize = 1 << 16;

/// Writes the workers' segments in order; returns the bytes written.
#[allow(clippy::disallowed_methods)] // a frame of 20 bytes
fn write_parts(out: &mut impl Write, parts: Vec<Done>) -> io::Result<u64> {
    // Each part's index once: any sort gives this order.
    let order = crate::order_by_key(parts.len(), |k| parts[k].0 as u64);
    let parts = crate::in_order(parts, &order);
    let mut written = 0;
    for (_, part) in parts {
        let (cursor, (body, layout)) = part.ok_or_else(|| io::Error::other("stream worker failed"))?;
        let mut frame = Vec::with_capacity(20);
        write_varint(&mut frame, cursor as u64);
        write_varint(&mut frame, ((body.len() as u64) << 2) | layout_code(layout));
        out.write_all(&frame)?;
        out.write_all(&body)?;
        written += (frame.len() + body.len()) as u64;
    }
    Ok(written)
}

/// A segment for a stream worker: its index among the round's, the base index, the new
/// data, where it starts, and its cursor if the locator placed it.
type Job<'a> = (usize, Arc<encode::Shared<'a>>, Cow<'a, [u8]>, usize, Option<usize>);

/// What a stream worker is sent: a segment, or to drop its spare tables and wait at the
/// barrier (each worker takes exactly one of these, as the others wait).
enum Work<'a> {
    Segment(Job<'a>),
    Clear(Arc<std::sync::Barrier>),
}
/// A worker's result: the segment's index, and its cursor and coding (none if it panicked).
type Done = (usize, Option<(usize, (Vec<u8>, encode::Layout))>);

/// Which part of the base a stream's segments are parsed against: all of a base up to
/// `span` bytes, else a window of `span` bytes around where the [`Locator`] finds each round
/// of new data, moved when that leaves its middle half.
struct Placer<'a> {
    base: &'a [u8],
    span: usize,
    new_len: usize,
    cfg: encode::Config,
    threads: usize,
    locator: Option<Locator<'a>>,
    /// The base window indexed now and its index.
    indexed: Option<((usize, usize), Arc<encode::Shared<'a>>)>,
    /// Base position minus new position, from the last windows the locator placed.
    diagonal: i128,
}

impl<'a> Placer<'a> {
    /// Drops the base index; the next round builds it again.
    fn release(&mut self) {
        drop(self.indexed.take());
    }

    #[inline]
    fn new(base: &'a [u8], span: usize, new_len: usize, cfg: encode::Config, threads: usize) -> Self {
        let whole = base.len() <= span;
        Self {
            base,
            span,
            new_len,
            cfg,
            threads,
            locator: (!whole).then(|| Locator::new(base, threads)),
            indexed: whole.then(|| ((0, base.len()), Arc::new(encode::Shared::build(base, None, None, new_len, cfg, threads)))),
            diagonal: 0,
        }
    }

    /// The index for a round of `windows` (new data at `offsets`, ending at `end`) and each
    /// window's cursor if placed here (else the index's own guess).
    #[allow(clippy::disallowed_methods)] // one a window of the round: one a thread
    fn round(&mut self, windows: &[Cow<'_, [u8]>], offsets: &[usize], end: usize) -> (Arc<encode::Shared<'a>>, Vec<Option<usize>>) {
        let len = self.base.len();
        let Some(locator) = &self.locator else {
            // A whole base, indexed again after a release.
            let (base, new_len, cfg, threads) = (self.base, self.new_len, self.cfg, self.threads);
            let (_, shared) = self.indexed.get_or_insert_with(|| {
                ((0, base.len()), Arc::new(encode::Shared::build(base, None, None, new_len, cfg, threads)))
            });
            return (Arc::clone(shared), vec![None; windows.len()]);
        };
        let placed: Vec<(Option<usize>, Option<usize>)> =
            windows.iter().zip(offsets).map(|(w, &o)| locator.find(w, on_base(o, self.diagonal, len))).collect();
        let mut found: Vec<i128> = placed
            .iter()
            .zip(offsets)
            .filter_map(|(p, &o)| p.1.map(|p| i128::try_from(p).unwrap_or(0) - i128::try_from(o).unwrap_or(0)))
            .collect();
        if !found.is_empty() {
            found.sort_unstable();
            self.diagonal = found[found.len() / 2];
        }
        let (from, to) = (on_base(offsets[0], self.diagonal, len), on_base(end, self.diagonal, len));
        let quarter = self.span / 4;
        let (want_lo, want_hi) = (from.saturating_sub(quarter), to.saturating_add(quarter).min(len));
        // Forward within reach: the window slides, indexing only the base it newly covers.
        if let Some((window, shared)) = self.indexed.as_mut()
            && window.0 <= want_lo
            && window.1 < want_hi
            && want_hi - window.1 <= self.span / 2
            && let Some(shared) = Arc::get_mut(shared)
        {
            shared.slide_to(want_hi, self.threads);
            *window = shared.window().unwrap_or(*window);
        }
        let fits = self.indexed.as_ref().is_some_and(|((lo, hi), _)| *lo <= want_lo && want_hi <= *hi);
        if !fits {
            let middle = from / 2 + to / 2;
            let lo = middle.saturating_sub(self.span / 2).min(len.saturating_sub(self.span));
            let window = (lo, (lo + self.span).min(len));
            // The old index goes before the new one is built: two would not fit the budget.
            drop(self.indexed.take());
            let shared = encode::Shared::build_window(self.base, window, self.new_len, self.cfg, self.threads);
            self.indexed = Some((window, Arc::new(shared)));
        }
        let cursors = placed
            .iter()
            .zip(offsets)
            .map(|(&(first, voted), &o)| Some(first.or(voted).unwrap_or_else(|| on_base(o, self.diagonal, len))))
            .collect();
        let shared = self.indexed.as_ref().map(|i| Arc::clone(&i.1));
        (shared.unwrap_or_else(|| Arc::new(encode::Shared::build(self.base, None, None, self.new_len, self.cfg, self.threads))), cursors)
    }
}

/// Bytes [`read_window`] reserves at most before reading.
const WINDOW_RESERVE: usize = 1 << 24;

/// Reads up to `limit` bytes, fewer only at the end of the stream.
#[allow(clippy::disallowed_methods)] // at most `WINDOW_RESERVE` to start, then as read: a window of the new data
fn read_window(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    // A damaged length may claim gigabytes: memory grows only with what arrives.
    let mut buf = Vec::with_capacity(limit.min(WINDOW_RESERVE));
    reader.by_ref().take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Encodes the `new_len` bytes read from `new` as a delta against `base`, writing it to
/// `out`, with bounded memory. Returns the delta's size. Inputs small enough to be worth
/// comparing as a whole are encoded in memory, exactly as [`crate::encode_with`] would; larger
/// ones window by window, without the whole-file archive and executable layers: a changed entry
/// of a zip archive among them is still expanded and coded on its own (up to
/// [`crate::Limits::archive_max_plain`]; from level 2, or level 1 with
/// [`Options::containers`]). Level 0 writes segmented level-1 deltas without container
/// expansion.
///
/// # Errors
///
/// Returns reading or writing errors, and `UnexpectedEof` if `new` holds fewer than
/// `new_len` bytes.
pub fn encode_stream(base: &[u8], new: impl Read, new_len: u64, mut out: impl Write, options: Options) -> io::Result<u64> {
    if !options.check {
        return encode_stream_from(base, new, None, new_len, out, options);
    }
    // The check value is taken as the new data is read, and written after the delta.
    out.write_all(&[CHECK_BYTE])?;
    let mut new = Hashing { inner: new, hasher: check::Hasher::default() };
    let written = encode_stream_from(base, &mut new, None, new_len, &mut out, options)?;
    out.write_all(&new.hasher.finish().to_le_bytes())?;
    Ok(written + 1 + CHECK_LEN as u64)
}

/// A reader of new data that takes its check value on the way.
struct Hashing<R> {
    inner: R,
    hasher: check::Hasher,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// A writer of rebuilt data that takes its check value on the way.
struct Hashed<'w> {
    out: &'w mut dyn Write,
    hasher: check::Hasher,
}

impl Write for Hashed<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.out.write(data)?;
        self.hasher.update(&data[..n]);
        Ok(n)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let n = self.out.write_vectored(bufs)?;
        let mut left = n;
        for buf in bufs {
            let take = left.min(buf.len());
            self.hasher.update(&buf[..take]);
            left -= take;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// A delta reader that holds back its last [`CHECK_LEN`] bytes, a checked delta's check value:
/// what it gives is the inner delta.
struct HoldBack<'r> {
    inner: &'r mut dyn Read,
    held: [u8; CHECK_LEN],
}

impl Read for HoldBack<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.len() <= CHECK_LEN {
            let mut more = [0u8; CHECK_LEN];
            let n = self.inner.read(&mut more[..buf.len()])?;
            // What is given: the held bytes, then those read; held: the last of them.
            let mut all = [0u8; 2 * CHECK_LEN];
            all[..CHECK_LEN].copy_from_slice(&self.held);
            all[CHECK_LEN..CHECK_LEN + n].copy_from_slice(&more[..n]);
            buf[..n].copy_from_slice(&all[..n]);
            self.held.copy_from_slice(&all[n..n + CHECK_LEN]);
            return Ok(n);
        }
        // Read after room for the held bytes, which come first; the last bytes read are held.
        let n = self.inner.read(&mut buf[CHECK_LEN..])?;
        buf[..CHECK_LEN].copy_from_slice(&self.held);
        self.held.copy_from_slice(&buf[n..n + CHECK_LEN]);
        Ok(n)
    }
}

/// Decodes the delta read from `delta` with `decode`, writing to `out`; a checked delta's inner
/// delta, whose data written is compared with the check value at the end.
fn checked_stream(
    delta: &mut dyn Read,
    out: &mut dyn Write,
    decode: impl FnOnce(&mut dyn Read, &mut dyn Write) -> io::Result<u64>,
) -> io::Result<u64> {
    let mut first = [0u8];
    read_exact_delta(delta, &mut first)?;
    if first[0] != CHECK_BYTE {
        return decode(&mut io::Cursor::new(first).chain(delta), out);
    }
    let mut held = HoldBack { inner: delta, held: [0; CHECK_LEN] };
    read_exact_delta(held.inner, &mut held.held)?;
    let mut inner_first = [0u8];
    read_exact_delta(&mut held, &mut inner_first)?;
    if inner_first[0] == CHECK_BYTE {
        return Err(invalid(Error::Corrupt));
    }
    let mut hashed = Hashed { out, hasher: check::Hasher::default() };
    let written = decode(&mut io::Cursor::new(inner_first).chain(&mut held), &mut hashed)?;
    // The inner delta must end where the check value starts.
    if read_byte(&mut held)?.is_some() {
        return Err(invalid(Error::Corrupt));
    }
    if hashed.hasher.finish().to_le_bytes() != held.held {
        return Err(invalid(Error::Mismatch));
    }
    Ok(written)
}

/// [`encode_stream`] of new data already in memory, not copied where it can be read in place.
pub(crate) fn encode_stream_in_memory(base: &[u8], new: &[u8], out: impl Write, options: Options) -> io::Result<u64> {
    encode_stream_from(base, io::empty(), Some(new), new.len() as u64, out, options)
}

/// [`encode_stream`] reading the new data from `whole` if given, else from `new`.
#[allow(clippy::disallowed_methods)] // one a segment in flight: `count`, a few a thread
fn encode_stream_from(
    base: &[u8],
    mut new: impl Read,
    whole: Option<&[u8]>,
    new_len: u64,
    mut out: impl Write,
    options: Options,
) -> io::Result<u64> {
    let _large = encode::LargeSpares::on();
    let log = options.lim().get(crate::limits::at::STREAM_SEGMENT_LOG);
    let segment = 1usize << log;
    let total =
        usize::try_from(new_len).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    if total < options.lim().min_streamed() {
        let data = match whole {
            Some(whole) => whole.to_vec(),
            None => read_window(&mut new, total)?,
        };
        if data.len() != total {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let delta = crate::encode_one(base, &data, options);
        out.write_all(&delta)?;
        return Ok(delta.len() as u64);
    }
    let threads = options.thread_count();
    // Rounds (their segments, the base window they place and its size) are planned for the
    // logical jobs ([`crate::plan_jobs`]), not the workers, which only code them.
    let plan = crate::plan_jobs(threads).max(1);
    let cfg = options.tuned().config();
    // Research (core round 33): the window and the rounds a window holds can be made small
    // (`NDT_STREAMWIN` bytes, `NDT_STREAMROUNDS`), so that a small base takes the located path.
    let base_window = crate::tune::get("STREAMWIN", options.lim().get(crate::limits::at::STREAM_WINDOW));
    let span = base_window.max(
        crate::tune::get("STREAMROUNDS", ROUNDS_PER_WINDOW)
            .saturating_mul(plan)
            .saturating_mul(segment),
    );
    let mut placer = Placer::new(base, span, total, cfg, threads);
    let mut head = Vec::new();
    segmented_header(&mut head, base.len() as u64, new_len);
    write_varint(&mut head, log as u64);
    out.write_all(&head)?;
    let mut written = head.len() as u64;
    // Workers live for the whole stream: each keeps its spare index tables (a segment's
    // target index is up to 128 MiB; allocated afresh for each segment, zeroing them was a
    // third of a 20 GB encode).
    let (jobs, job_queue) = mpsc::channel::<Work<'_>>();
    let job_queue = Mutex::new(job_queue);
    let (done, results) = mpsc::channel::<Done>();
    std::thread::scope(|scope| -> io::Result<u64> {
        // Owned here, so that leaving (also early, on an error) lets the workers finish.
        let (jobs, results) = (jobs, results);
        // A round codes at most `plan` segments, and the stream has `total.div_ceil(segment)`:
        // more workers would wait for nothing. Threads the system does not start leave the jobs
        // to those running; without threads (or none started) this one codes the round's jobs,
        // as the workers would, once it has sent them all.
        let mut workers = 0;
        while crate::sync::THREADS && workers < threads.min(plan).min(total.div_ceil(segment)).max(1) {
            let (job_queue, done) = (&job_queue, done.clone());
            let Ok(_) = std::thread::Builder::new().spawn_scoped(scope, move || work(job_queue, &done)) else { break };
            workers += 1;
        }
        let here = (workers == 0).then(|| done.clone());
        drop(done);
        let mut reader = Reader { new: &mut new, whole, start: 0, total, segment, pending: VecDeque::new() };
        let mut walker = Walker::new(base, total, options);
        loop {
            reader.fill(plan)?;
            let Some(&(first, _)) = reader.pending.front() else { break };
            walker.walk(&reader.pending);
            // An archive entry that starts in the next segment is coded on its own; segments
            // before it, and any the walker has looked past, go to the workers.
            let group = walker.groups.front().filter(|g| g.start <= first).cloned();
            if let Some(group) = group {
                walker.groups.pop_front();
                // The headers after the entry, up to a segment on, are walked first: the next
                // one is often in its last segment, which goes with it. Entries whose headers
                // that segment holds are coded with it, unexpanded.
                reader.fill_past(group.end.saturating_add(segment))?;
                walker.walk(&reader.pending);
                let reach = group.end.checked_next_multiple_of(segment).unwrap_or(usize::MAX);
                walker.groups.retain(|g| g.header >= reach);
                let range = reader.take_until(group.end)?;
                // The entry is coded in memory: the workers' spare tables and the stream's base
                // index give it the room (the index is rebuilt for the next round).
                clear_workers(&jobs, workers)?;
                placer.release();
                let coded = archive_group(base, &range, first, &group, segment, options);
                out.write_all(&coded)?;
                written += coded.len() as u64;
                continue;
            }
            let mut take = walker.round_size(&reader.pending, plan);
            // The walker waits on a header the segments read so far end in the middle of: one
            // more segment, unless the stream ends here (then the header is not a zip's).
            if take == 0 {
                if reader.start < total {
                    reader.fill(reader.pending.len() + 1)?;
                    continue;
                }
                take = 1;
            }
            let round: Vec<(usize, Cow<'_, [u8]>)> = reader.pending.drain(..take).collect();
            let offsets: Vec<usize> = round.iter().map(|r| r.0).collect();
            let windows: Vec<Cow<'_, [u8]>> = round.into_iter().map(|r| r.1).collect();
            let end = offsets.last().map_or(0, |&o| o + windows.last().map_or(0, |w| w.len()));
            let (shared, cursors) = placer.round(&windows, &offsets, end);
            let count = windows.len();
            for (k, (window, offset)) in windows.into_iter().zip(offsets).enumerate() {
                jobs.send(Work::Segment((k, Arc::clone(&shared), window, offset, cursors[k])))
                    .map_err(|_| io::Error::other("stream worker stopped"))?;
            }
            drop(shared);
            // The next round is read while this one is coded.
            reader.fill(plan)?;
            if let Some(done) = &here {
                work_queued(&job_queue, done);
            }
            let mut parts: Vec<Done> = Vec::with_capacity(count);
            for _ in 0..count {
                parts.push(results.recv().map_err(|_| io::Error::other("stream worker stopped"))?);
            }
            written += write_parts(&mut out, parts)?;
        }
        drop(jobs);
        Ok(written)
    })

}

/// Decodes `delta` (one that is not segmented) and writes what it rebuilds, its long base copies
/// straight from `base` (see [`crate::codec::Output`]).
/// `delta` is the decoder's own, read for this decode and dropped after it: its parts read for
/// the last time may be given back ([`crate::set_input_release`]).
fn write_holed(base: &[u8], delta: &[u8], lim: crate::Lim<'_>, out: impl Write) -> io::Result<u64> {
    let scope = crate::ReleaseScope::new();
    let data = crate::decode_one_output(base, delta, lim, true).map_err(invalid)?;
    drop(scope);
    write_pieces(out, &data.pieces(base))
}

/// Writes `pieces` in order, many in one call where `out` takes them so (`writev`): written one
/// by one, each hole of a few KB was a system call of its own. Returns how many bytes that was.
fn write_pieces(mut out: impl Write, pieces: &[&[u8]]) -> io::Result<u64> {
    if let [whole] = pieces {
        out.write_all(whole)?;
        return Ok(whole.len() as u64);
    }
    let mut slices: Vec<io::IoSlice<'_>> = pieces.iter().filter(|p| !p.is_empty()).map(|p| io::IoSlice::new(p)).collect();
    let mut rest = &mut slices[..];
    while !rest.is_empty() {
        // At most what the system takes in one call (IOV_MAX is 1024 on Linux and macOS).
        let n = rest.len().min(1024);
        match out.write_vectored(&rest[..n]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => io::IoSlice::advance_slices(&mut rest, written),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(pieces.iter().map(|p| p.len() as u64).sum())
}

/// The next byte of `reader`, `None` at its end (reads interrupted by a signal are retried).
fn read_byte(reader: &mut (impl Read + ?Sized)) -> io::Result<Option<u8>> {
    let mut byte = [0u8];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn read_varint_io(reader: &mut impl Read) -> io::Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let mut byte = [0u8];
        read_exact_delta(reader, &mut byte)?;
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            // As read_varint: past 64 bits, or not minimal, is corrupt.
            return if (shift > 0 && byte[0] == 0) || (shift == 63 && byte[0] > 1) { Err(invalid(Error::Corrupt)) } else { Ok(value) };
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
pub fn decode_stream_mut(base: &mut [u8], mut delta: impl Read, mut out: impl Write, options: DecodeOptions) -> io::Result<u64> {
    options.run(|lim| checked_stream(&mut delta, &mut out, |delta, out| decode_stream_mut_inner(base, delta, out, lim)))
}

/// [`decode_stream_mut`] refusing output over `limit` bytes.
fn decode_stream_mut_inner(
    base: &mut [u8],
    mut delta: impl Read,
    out: impl Write,
    lim: crate::Lim<'_>,
) -> io::Result<u64> {
    let mut version = [0u8];
    read_exact_delta(&mut delta, &mut version)?;
    if version[0] != filter::FILTER_BYTE {
        let mut delta = io::Cursor::new(version).chain(delta);
        let mut out = out;
        return decode_stream_signed(base, &mut Source::Reader(&mut delta), &mut out, lim, None);
    }
    let mut whole = version.to_vec();
    delta.read_to_end(&mut whole)?;
    let mut out = out;
    decode_filtered_whole(base, &whole, &mut out, lim)
}

/// [`decode_stream_mut`] of the filtered delta `whole`, in memory.
fn decode_filtered_whole(base: &mut [u8], whole: &[u8], out: &mut dyn Write, lim: crate::Lim<'_>) -> io::Result<u64> {
    let (choice, inner) = filter::split(&whole[1..]).map_err(invalid)?;
    if choice.filter == filter::MACHO_SIGNATURE {
        let (tables, inner) = crate::signed_inner(inner).map_err(invalid)?;
        if let Ok(size) = crate::inner_len(base.len(), inner) {
            let seg_core = inner.first().is_some_and(|&b| b & 3 == 0b10)
                && crate::read_varint(inner).is_ok_and(|(head, _)| (head >> 2) & 3 == crate::LAYOUT_SEGMENTED);
            if seg_core || inner.first() == Some(&filter::FILTER_BYTE) {
                match Signing::new(&tables, size) {
                    Ok(signing) => {
                        let mut sign_hold = lim.hold(0).map_err(invalid)?;
                        sign_hold.base_kept(true);
                        let sign_lim = sign_hold.lim(lim.out);
                        let signing = signing.with_hold(&sign_hold);
                        let mut signed = Signed { out, signing: &signing, at: 0, carry: Vec::new(), refused: false };
                        let written = if seg_core {
                            Some(decode_stream_signed(base, &mut Source::Reader(&mut &inner[..]), &mut signed, sign_lim, Some(&signing))?)
                        } else {
                            decode_filtered(base, inner, &mut signed, sign_lim, Some(&signing))?
                        };
                        if let Some(written) = written {
                            return if signed.refused { Err(invalid(Error::Corrupt)) } else { Ok(written) };
                        }
                    }
                    Err(e) => {
                        // Tables outside the data: corrupt once the inner delta decodes, as to the decoders
                        // that hold the output (they check the tables against what it rebuilt), so that a
                        // fault in the inner delta is named first.
                        decode_stream_mut_inner(base, inner, io::sink(), lim)?;
                        return Err(invalid(e));
                    }
                }
            }
        }
    } else if let Some(written) = decode_filtered(base, whole, out, lim, None)? {
        return Ok(written);
    }
    let data = crate::decode_one_mut(base, whole, lim).map_err(invalid)?;
    out.write_all(&data)?;
    Ok(data.len() as u64)
}

/// `out` for the data of a signed Mach-O image, its page hashes written into the slots
/// ([`Signing::write`]). An internal signature validation refusal latches `refused` and stops
/// forwarding bytes so the inner decode finishes and any inner fault is named first.
struct Signed<'s, 't, 'h, 'w> {
    out: &'w mut dyn Write,
    signing: &'s Signing<'t, 'h>,
    at: usize,
    carry: Vec<u8>,
    refused: bool,
}

impl Write for Signed<'_, '_, '_, '_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if !self.refused {
            let out = &mut *self.out;
            if !self.signing.write(self.at, data, &mut self.carry, &mut |bytes| out.write_all(bytes))? {
                self.refused = true;
                self.carry = Vec::new();
            }
            self.at += data.len();
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.refused { Ok(()) } else { self.out.flush() }
    }
}

/// Decodes `delta` if it is an in-place filter's around a segmented delta (as most
/// executables' are), returning `None` for others: the segments are decoded in parallel
/// against the base filtered in place, while this thread undoes the filter on them in order and
/// writes what is final ([`filter::Undo`]). Written after the whole decode, the output was the
/// serial part (ELF ARM64 gh, 39 MB on two threads: 30 ms to decode, as long again to write).
fn decode_filtered(
    base: &mut [u8],
    delta: &[u8],
    out: &mut dyn Write,
    lim: crate::Lim<'_>,
    sign: Option<&Signing<'_, '_>>,
) -> io::Result<Option<u64>> {
    let (choice, inner) = filter::split(&delta[1..]).map_err(invalid)?;
    if !filter::in_place(choice.filter) || inner.first().is_none_or(|&b| b & 3 != 0b10) {
        return Ok(None);
    }
    let Ok((head, used)) = crate::read_varint(inner) else {
        return Ok(None);
    };
    if (head >> 2) & 3 != crate::LAYOUT_SEGMENTED {
        return Ok(None);
    }
    let Ok(size) = crate::inner_len(base.len(), inner) else {
        return Ok(None);
    };
    lim.output(size).map_err(invalid)?;
    let (segment, parts, read) = crate::segment_entries(base.len(), &inner[used..], size);
    // Where its tables hold, the caller's base filtered or the process aborted, never left part
    // filtered (it was refused part rewritten; council round 16, Opus L1), as `decode_one_mut`.
    let _ = choice.filter_base(base, lim, false).map_err(invalid)?;
    let filtered = crate::Filtered::new(base, |base| choice.apply_held(base, 0, false), lim);
    let lim = filtered.lim(lim.out);
    let written = match read {
        Ok(()) => undo_in_order(&filtered, choice, &parts, (segment, size), (out, lim), sign),
        // Entries up to one that does not read: decoded first (a fault in them comes first in
        // the delta, as one streaming it meets it), then that one is named.
        Err(e) => parts
            .iter()
            .try_fold(0, |at, &(cursor, layout, body, units)| {
                let len = units.saturating_mul(segment).min(size - at);
                crate::decode_segment_output(&filtered, body, (layout, len, cursor), Vec::new(), false, lim).map(|_| at + len)
            })
            .and(Err(e))
            .map_err(invalid),
    };
    if written.is_err()
        && let Some(sign) = sign
    {
        sign.refuse();
    }
    drop(filtered);
    written.map(Some)
}

/// The segments exposed to [`filter::Undo::plan`] so far, in deterministic one-thread discovery
/// order; the first byte it needs that is not yet exposed is noted.
struct Decoded<'a> {
    ready: &'a std::collections::BTreeMap<usize, Vec<u8>>,
    seen: &'a [usize],
    starts: &'a [usize],
    size: usize,
    missing: core::cell::Cell<Option<usize>>,
}

impl filter::Bytes for Decoded<'_> {
    fn size(&self) -> usize {
        self.size
    }

    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        if self.missing.get().is_some() || at.checked_add(N)? > self.size {
            return None;
        }
        let mut bytes = [0u8; N];
        let mut done = 0;
        while done < N {
            let pos = at + done;
            let k = self.starts.partition_point(|&s| s <= pos) - 1;
            let Some(part) = self.seen.contains(&k).then(|| self.ready.get(&k)).flatten() else {
                self.missing.set(self.missing.get().or(Some(pos)));
                return None;
            };
            let from = &part[pos - self.starts[k]..];
            let n = from.len().min(N - done);
            bytes[done..done + n].copy_from_slice(&from[..n]);
            done += n;
        }
        Some(bytes)
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_WORKER_PANIC: core::cell::Cell<Option<usize>> = const { core::cell::Cell::new(None) };
    static TEST_UNDO_STATS: core::cell::Cell<(usize, Option<bool>)> = const { core::cell::Cell::new((0, None)) };
    static TEST_HOLD_SEGMENT: core::cell::Cell<Option<(usize, usize)>> = const { core::cell::Cell::new(None) };
    static TEST_HOLD_REACHED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Decodes the segments `parts` of `size` bytes of filtered data against `base` (filtered),
/// writing the data to `out` with `choice` undone. The segments the filter's headers are in go
/// first; until those are read nothing is written. Filters [`filter::Undo`] cannot undo as the
/// data comes are undone on all of it at the end. With `sign`, the workers hash the pages of
/// the segments they decode, and the pages the undoing changes are hashed again as written.
#[allow(clippy::too_many_lines)]
#[allow(clippy::disallowed_methods)] // one a segment in flight (as far ahead as the threads), `plan_seen` (at most 32), and `held` within the room made just before
fn undo_in_order(
    base: &[u8],
    choice: filter::Choice,
    parts: &[crate::Part<'_>],
    (segment, size): (usize, usize),
    (out, lim): (&mut dyn Write, crate::Lim<'_>),
    sign: Option<&Signing<'_, '_>>,
) -> io::Result<u64> {
    let starts: Vec<usize> = parts.iter().scan(0usize, |at, p| Some(core::mem::replace(at, at.saturating_add(p.3.saturating_mul(segment))))).collect();
    // Hashed in the workers only where the filter is undone in pieces (others change all).
    let prehash = sign.filter(|_| {
        choice.filter & filter::ARM64_CODE == 0
            && matches!(filter::table_filter(choice.filter), 0 | filter::ELF_RELA | filter::PE_TABLES | filter::ELF_TABLES | filter::MACHO_TABLES | filter::PE_UNWIND)
    });
    let work = parts.iter().fold(0u64, |acc, &(_, layout, body, units)| {
        let bytes = units.saturating_mul(segment);
        acc.saturating_add(crate::segment_work(layout, body, bytes)).saturating_add(hash_work(prehash, bytes))
    });
    // With a finite memory limit and Filter 8 streaming hashes, run segments sequentially so
    // `Signing::reserve` charges/releases deterministic hash memory on the coordinator without
    // schedule-dependent budget races against worker takes (council r27, Astra F2).
    let mut threads = if lim.limited() && sign.is_some() { 1 } else { crate::decode_threads(parts.len(), (parts.len(), work)) };
    let mut ahead = decode_ahead(threads, segment);
    // The longest segment.
    let widest = parts.iter().map(|p| p.3).max().unwrap_or(0).saturating_mul(segment).min(size);
    let buffers = crate::Buffers::default();
    // What the undoing holds once the headers are read, with a limit: the segments decoded after
    // that are decoded inside it.
    let undo_hold = crate::sync::Once::new();
    // Segments are decoded by the workers and, for a fault's order, this thread: each as one of
    // the workers this thread waits for (its takes inside what this thread holds while it waits).
    let starter = crate::sync::Workers::here();
    let decode = |k: usize| {
        let _working = starter.enter();
        let (cursor, layout, body, units) = parts[k];
        let len = units.saturating_mul(segment).min(size - starts[k]);
        let lim = undo_hold.get().map_or(lim, |h: &crate::sync::Hold<'_>| h.lim(lim.out));
        let part = crate::decode_segment_output(base, body, (layout, len, cursor), buffers.take(), false, lim).map(|p| p.buf);
        if let (Some(prehash), Ok(part)) = (prehash, &part)
            && !lim.limited()
        {
            prehash.hash_inside(starts[k], part, false);
        }
        part
    };
    let mut order: VecDeque<usize> = (0..parts.len()).collect();
    let mut ready = std::collections::BTreeMap::new();
    // `None` while the headers are read; then how the filter is undone (`None`: at the end).
    // Segments are revealed to `Undo::plan` in exact one-thread discovery order (`plan_seen`),
    // so the 32-segment cap and resulting memory-limit decision do not depend on worker arrival
    // order or thread count.
    let mut plan: Option<Option<filter::Undo>> = None;
    let mut plan_seen = Vec::new();
    let mut need = Some(0usize);
    #[cfg(test)]
    let (mut plan_calls, ready_count, hold_reached) = (
        0usize,
        core::sync::atomic::AtomicUsize::new(0),
        core::sync::atomic::AtomicBool::new(false),
    );
    #[cfg(test)]
    {
        TEST_UNDO_STATS.set((0, None));
        TEST_HOLD_REACHED.set(false);
    }
    let (mut held, mut held_at, mut next) = (Vec::new(), 0, 0);
    let (jobs, queue) = mpsc::channel::<usize>();
    let queue = Mutex::new(queue);
    let scope_res = std::thread::scope(|scope| -> io::Result<()> {
        // Dropped on any return, which ends the workers.
        let jobs = jobs;
        let (results, decoded) = mpsc::channel();
        let (mut workers, mut decoding) = (0, 0);
        // Earliest post-planning worker decode fault `(k, e)`: once `plan.is_some()`, earlier
        // segments `< k` are still decoded, written, and undone via `Undo::advance` in order so
        // earlier caller write errors propagate directly and, under a finite memory limit, an
        // earlier undo refusal beats `k`'s fault (matching one thread); without a memory limit,
        // `Undo::advance` failures defer to the earliest inner decode fault via `first_fault`.
        let mut fault: Option<(usize, Error)> = None;
        // A segment's fault is named only as the first in segment order: those before it not
        // decoded yet are decoded in order first (threads finish in any order, and the filter's
        // plan decodes ahead for its headers), and the first that fails is named.
        let first_fault = |k: usize, e: Error, ready: &std::collections::BTreeMap<usize, Vec<u8>>, next: usize| {
            let earlier = (next..k).filter(|j| !ready.contains_key(j)).find_map(|j| decode(j).err());
            invalid(earlier.unwrap_or(e))
        };
        'segments: while next < parts.len() {
            // On this thread once one is left, or while planning under a memory limit so non-header
            // segments are never decoded before `undo_hold` is acquired, but never while segments
            // are with a worker: those are taken below first.
            if (threads == 1 || (lim.limited() && plan.is_none())) && decoding == 0 {
                let k = order.pop_front().ok_or_else(|| invalid(Error::Corrupt))?;
                let part = decode(k).map_err(|e| first_fault(k, e, &ready, next))?;
                ready.insert(k, part);
            } else {
                // Segments are decoded at most `ahead` ahead of the writing (any number while the
                // headers are read: the ones they are in are waited for; those decoded early
                // wait in `ready`, so one is always decoding).
                while decoding < ahead && (plan.is_none() || decoding == 0 || decoding + ready.len() < ahead) {
                    // Once `plan.is_some()`, `order` is ascending; never dispatch at or past `fault`.
                    if order.front().is_none_or(|&k| fault.as_ref().is_some_and(|&(fk, _)| k >= fk)) {
                        break;
                    }
                    let Some(k) = order.pop_front() else { break };
                    if workers < threads {
                        let (queue, results, decode) = (&queue, results.clone(), &decode);
                        let asked = crate::asked();
                        #[cfg(test)]
                        let (panic_on, hold_seg, ready_count, hold_reached) =
                            (TEST_WORKER_PANIC.get(), TEST_HOLD_SEGMENT.get(), &ready_count, &hold_reached);
                        let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                            let _guard = PanicGuard(&results);
                            let _threads = crate::ThreadsScope::new(asked);
                            loop {
                                let job = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).recv();
                                let Ok(k) = job else { break };
                                #[cfg(test)]
                                {
                                    assert_ne!(panic_on, Some(k), "injected undo worker panic on segment {k}");
                                    if let Some((target, wait_for)) = hold_seg && k == target {
                                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                                        while ready_count.load(core::sync::atomic::Ordering::Acquire) < wait_for
                                            && std::time::Instant::now() < deadline
                                        {
                                            std::thread::sleep(std::time::Duration::from_millis(1));
                                        }
                                        if ready_count.load(core::sync::atomic::Ordering::Acquire) >= wait_for {
                                            hold_reached.store(true, core::sync::atomic::Ordering::Release);
                                        }
                                    }
                                }
                                if results.send(Some((k, decode(k)))).is_err() {
                                    break;
                                }
                            }
                        });
                        if spawned.is_ok() {
                            workers += 1;
                        } else {
                            // The system starts no more threads: those running take the
                            // segments (as far ahead as for them), or (none yet) this one, as on
                            // one thread.
                            threads = workers.max(1);
                            ahead = decode_ahead(threads, segment);
                            if workers == 0 {
                                order.push_front(k);
                                continue 'segments;
                            }
                        }
                    }
                    // Workers only stop once the queue is dropped.
                    let _ = jobs.send(k);
                    decoding += 1;
                }
                let Some((k, part)) = decoded.recv().map_err(|_| invalid(Error::Corrupt))? else {
                    return Err(invalid(Error::Corrupt));
                };
                decoding -= 1;
                #[cfg(test)]
                ready_count.fetch_add(1, core::sync::atomic::Ordering::Release);
                match part {
                    Ok(part) if fault.as_ref().is_none_or(|&(fk, _)| k < fk) => {
                        ready.insert(k, part);
                    }
                    Ok(_) => {}
                    Err(e) if plan.is_some() => {
                        if fault.as_ref().is_none_or(|&(fk, _)| k < fk) {
                            fault = Some((k, e));
                            while let Some(&j) = ready.keys().next_back() {
                                if j < k {
                                    break;
                                }
                                ready.remove(&j);
                            }
                        }
                    }
                    Err(e) => return Err(first_fault(k, e, &ready, next)),
                }
            }
            while let Some(k) = need.filter(|k| plan.is_none() && ready.contains_key(k)) {
                need = None;
                plan_seen.push(k);
                let view = Decoded { ready: &ready, seen: &plan_seen, starts: &starts, size, missing: core::cell::Cell::new(None) };
                #[cfg(test)]
                {
                    plan_calls += 1;
                }
                let undo = filter::Undo::plan(choice, &view);
                if let Some(at) = view.missing.get()
                    && plan_seen.len() < 32
                {
                    let next_need = starts.partition_point(|&s| s <= at) - 1;
                    need = Some(next_need);
                    if let Some(i) = order.iter().position(|&j| j == next_need) {
                        order.remove(i);
                        order.push_front(next_need);
                    }
                    continue;
                }
                let undo = undo.filter(|_| view.missing.get().is_none());
                #[cfg(test)]
                TEST_UNDO_STATS.set((plan_calls, Some(undo.is_some())));
                match &undo {
                    // Held besides the segments: the tables' words and records, and a table's
                    // span with a segment after it ([`filter::Undo::span`]) where a segment's
                    // room does not hold them (reserved once, the segment's buffer still held).
                    Some(u) if lim.limited() => {
                        // With a memory limit, header segments decoded sequentially on this
                        // thread, so no worker is in flight before `undo_hold` is acquired.
                        // Archive entries, which hold memory of their own, stay on this thread.
                        debug_assert_eq!(decoding, 0);
                        if parts.iter().any(|p| p.1 == crate::LAYOUT_SEGMENTED) {
                            threads = 1;
                        }
                        let span = u.span().saturating_add(widest);
                        let more = if span > crate::sync::room(segment) { span } else { 0 };
                        let tables = lim.hold(u.held_memory().saturating_add(more)).map_err(invalid)?;
                        undo_hold.get_or_init(|| tables);
                    }
                    Some(_) => {}
                    None => held.try_reserve_exact(size).map_err(|_| invalid(Error::TooLarge))?,
                }
                plan = Some(undo);
            }
            let Some(undo) = &mut plan else { continue };
            while let Some(part) = ready.remove(&next) {
                // Undone at the end, the segments are gathered into the room reserved for all.
                if held.is_empty() && undo.is_some() {
                    held_at = starts[next];
                    buffers.give(core::mem::replace(&mut held, part));
                } else {
                    if let Some(u) = undo {
                        held.try_reserve_exact(u.span().saturating_add(widest).saturating_sub(held.len())).map_err(|_| invalid(Error::TooLarge))?;
                    }
                    held.extend_from_slice(&part);
                    buffers.give(part);
                }
                next += 1;
                if let Some(undo) = undo {
                    let adv_lim = undo_hold.get().map_or(lim, |h| h.lim(lim.out));
                    let advanced = {
                        let _working = starter.enter();
                        undo.advance(&mut held, held_at, size, adv_lim)
                    };
                    let done = match advanced {
                        Ok(done) => done.min(held_at + held.len()) - held_at,
                        // Without a memory limit, inner decode faults take precedence over a
                        // structural undo refusal (e.g. Filter 13 `PeLayout::few` / `left`),
                        // matching whole-buffer `decode` across all thread counts and schedules.
                        Err(e) if !lim.limited() => {
                            let (end, err) = fault.unwrap_or((parts.len(), e));
                            return Err(first_fault(end, err, &ready, next));
                        }
                        Err(e) => return Err(invalid(e)),
                    };
                    if let Some(prehash) = prehash {
                        prehash.forget(undo.changed.clone());
                    }
                    if let Some(sign) = sign {
                        let mut pos = held_at;
                        for chunk in held[..done].chunks(1 << 20) {
                            sign.reserve(pos, chunk.len(), adv_lim).map_err(invalid)?;
                            out.write_all(chunk)?;
                            pos += chunk.len();
                        }
                    } else {
                        out.write_all(&held[..done])?;
                    }
                    held.drain(..done);
                    held_at += done;
                    // All written: its buffer goes back for the next segment (one buffer, not
                    // two, cycles through a one-thread decode, as without a filter); one
                    // reserved for a table's span is let go.
                    if held.is_empty() {
                        let buffer = core::mem::take(&mut held);
                        if buffer.capacity() <= crate::sync::room(widest) {
                            buffers.give(buffer);
                        }
                    }
                }
            }
            if let Some((fk, e)) = fault.take() {
                if next == fk {
                    return Err(invalid(e));
                }
                fault = Some((fk, e));
            }
        }
        Ok(())
    });
    #[cfg(test)]
    TEST_HOLD_REACHED.set(hold_reached.load(core::sync::atomic::Ordering::Acquire));
    scope_res?;
    drop(undo_hold);
    match plan {
        Some(None) => {
            if let Some(prehash) = prehash {
                prehash.forget(0..size);
            }
            choice.apply_limited(&mut held, 1, false, lim).map_err(invalid)?;
            if let Some(sign) = sign {
                let mut pos = 0;
                for chunk in held.chunks(1 << 20) {
                    sign.reserve(pos, chunk.len(), lim).map_err(invalid)?;
                    out.write_all(chunk)?;
                    pos += chunk.len();
                }
            } else {
                out.write_all(&held)?;
            }
        }
        _ if !held.is_empty() => return Err(invalid(Error::Corrupt)),
        _ => {}
    }
    Ok(size as u64)
}

/// Decodes a delta read from `delta` against `base`, writing the rebuilt data to `out` with
/// bounded memory for segmented (large) deltas. Returns the number of bytes written.
///
/// It decodes every delta [`crate::decode`] decodes against one version, to the same bytes (a
/// delta made after a history needs [`crate::decode`] with the history), and [`crate::decode`]
/// decodes every delta [`encode_stream`] writes.
///
/// `options` sets the most output and memory to accept (for deltas from untrusted sources:
/// [`DecodeOptions::max_output`] and [`DecodeOptions::max_memory`]) and the threads to use.
///
/// # Errors
///
/// Returns reading or writing errors, and `InvalidData` carrying an [`Error`] if the delta is
/// malformed, does not belong to `base` or would exceed the limit
/// (`e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>())`).
pub fn decode_stream(base: &[u8], mut delta: impl Read, mut out: impl Write, options: DecodeOptions) -> io::Result<u64> {
    options.run(|lim| {
        checked_stream(&mut delta, &mut out, |delta, out| {
            decode_stream_signed(base, &mut Source::Reader(delta), out, lim, None)
        })
    })
}

/// Not part of the public API (hidden): the command-line tool's, which maps a delta file and
/// catches the SIGBUS of one that shrinks meanwhile, as a library cannot. As
/// [`decode_stream_mut`], for a delta the program holds in memory for this decode
/// only, as a file it mapped: segments are decoded where they are in `delta` rather than
/// copied, and the parts read for the last time go to the function [`crate::set_input_release`]
/// set (the program may give their pages back: the decoder does not read them again).
///
/// # Errors
///
/// As [`decode_stream`].
#[doc(hidden)]
pub fn decode_mapped_mut(base: &mut [u8], delta: &[u8], mut out: impl Write, options: DecodeOptions) -> io::Result<u64> {
    options.run(|lim| {
        let (delta, check) = check::split(delta).map_err(invalid)?;
        let mut decode = |out: &mut dyn Write| {
            if delta.first() == Some(&filter::FILTER_BYTE) {
                return decode_filtered_whole(base, delta, out, lim);
            }
            decode_stream_signed(base, &mut Source::Mapped { all: delta, at: 0 }, out, lim, None)
        };
        let Some(check) = check else {
            return decode(&mut out);
        };
        let mut hashed = Hashed { out: &mut out, hasher: check::Hasher::default() };
        let written = decode(&mut hashed)?;
        if hashed.hasher.finish() != check {
            return Err(invalid(Error::Mismatch));
        }
        Ok(written)
    })
}

/// [`decode_stream`], with the workers hashing the pages of `sign` in the segments
/// they decode.
fn decode_stream_signed(
    base: &[u8],
    delta: &mut Source<'_, '_>,
    mut out: &mut dyn Write,
    lim: crate::Lim<'_>,
    sign: Option<&Signing<'_, '_>>,
) -> io::Result<u64> {
    let mark = delta.at();
    let mut version = [0u8];
    read_exact_delta(delta, &mut version)?;
    if version[0] == crate::raw::RAW_BYTE {
        // Level 0 without copies from the new data: written straight from base and delta, without
        // building the new data in memory (on small edits of MB-sized files, allocating and
        // zeroing that memory was most of the time).
        let whole = delta.rest(mark, version.to_vec())?;
        if let Some(pieces) = crate::raw::pieces(base, &whole, lim).map_err(invalid)? {
            // One by one: pieces of 64 bytes and more on average, which the writer's buffer
            // gathers more cheaply than the system takes them as many (vectored).
            let mut written = 0;
            for piece in pieces {
                out.write_all(piece)?;
                written += piece.len() as u64;
            }
            return Ok(written);
        }
        let data = crate::decode_one(base, &whole, lim).map_err(invalid)?;
        out.write_all(&data)?;
        return Ok(data.len() as u64);
    }
    if version[0] & 3 != 0b10 {
        // Layers, the history and splices (bit-packed headers) are decoded whole.
        let whole = delta.rest(mark, version.to_vec())?;
        return write_holed(base, &whole, lim, out);
    }
    let head = read_varint_io(&mut io::Cursor::new(version).chain(&mut *delta))?;
    let mut head_bytes = Vec::new();
    write_varint(&mut head_bytes, head);
    let new_len = crate::inner_len(base.len(), &head_bytes).map_err(invalid)?;
    lim.output(new_len).map_err(invalid)?;
    let segmented = (head >> 2) & 3 == crate::LAYOUT_SEGMENTED;
    if !segmented {
        let rest = delta.rest(mark, head_bytes)?;
        return write_holed(base, &rest, lim, out);
    }
    let release = matches!(delta, Source::Mapped { .. });
    let log = read_varint_io(&mut *delta)?;
    if !crate::segment_log_valid(log, new_len) {
        return Err(invalid(Error::Corrupt));
    }
    // A segment larger than the address space (32-bit targets) is longer than any data here:
    // as many segments as on 64-bit, one.
    let segment = usize::try_from(1u64 << log).unwrap_or(usize::MAX);
    let max_body = crate::max_body(log);
    // The next segment's header and body, with the length it rebuilds, or `None` at the end.
    // An archive entry's group is taken apart into its own segments where it can be.
    let mut at = 0;
    let mut inner: VecDeque<Segment> = VecDeque::new();
    let next = || -> io::Result<Option<Segment>> {
        if let Some(job) = inner.pop_front() {
            return Ok(Some(job));
        }
        if at >= new_len {
            return Ok(None);
        }
        // As the in-memory decoder: a segment cannot start past the end of the base.
        let cursor = usize::try_from(read_varint_io(&mut *delta)?)
            .ok()
            .filter(|&c| c <= base.len())
            .ok_or_else(|| invalid(Error::Corrupt))?;
        let word = read_varint_io(&mut *delta)?;
        let (units, layout) = if word & 3 == crate::LAYOUT_SEGMENTED {
            let units = usize::try_from(read_varint_io(&mut *delta)?)
                .ok()
                .filter(|&u| u <= (new_len - at).div_ceil(segment))
                .ok_or_else(|| invalid(Error::Corrupt))?;
            let layout = read_varint_io(&mut *delta)?;
            if !crate::group_valid(units, layout) {
                return Err(invalid(Error::Corrupt));
            }
            (units, layout)
        } else {
            (1, word & 3)
        };
        if word >> 2 > max_body.saturating_mul(units as u64) {
            return Err(invalid(Error::Corrupt));
        }
        let body = delta.window(usize::try_from(word >> 2).map_err(|_| invalid(Error::Corrupt))?)?;
        if body.len() as u64 != word >> 2 {
            return Err(invalid(Error::Truncated));
        }
        let len = units.saturating_mul(segment).min(new_len - at);
        at += len;
        if layout == crate::LAYOUT_SEGMENTED {
            // Parts of a mapped body stay where they are.
            let parts = match &body {
                Cow::Borrowed(whole) => crate::archive_segments(base.len(), whole, len, cursor)
                    .map(|(slice, parts)| (slice, parts.into_iter().map(|(c, l, b, n)| (c, l, Cow::Borrowed(b), n)).collect::<Vec<_>>())),
                Cow::Owned(whole) => crate::archive_segments(base.len(), whole, len, cursor)
                    .map(|(slice, parts)| (slice, parts.into_iter().map(|(c, l, b, n)| (c, l, Cow::Owned(b.to_vec()), n)).collect())),
            };
            if let Some((slice, parts)) = parts {
                inner.extend(parts.into_iter().map(|(c, layout, body, n)| (c, layout, body, n, slice.clone())));
                return Ok(inner.pop_front());
            }
        }
        Ok(Some((cursor, layout, body, len, 0..base.len())))
    };
    decode_in_order(base, next, (&mut out, lim), (new_len.div_ceil(segment), segment), sign, release)?;
    // The delta ends with its last segment, as in memory.
    if !delta.at_end()? {
        return Err(invalid(Error::Corrupt));
    }
    Ok(new_len as u64)
}

/// The hashing of `sign` on `len` bytes, in nanoseconds of one core, as [`crate::segment_work`].
fn hash_work(sign: Option<&Signing<'_, '_>>, len: usize) -> u64 {
    sign.map_or(0, |_| crate::codesign::HASH_WORK.saturating_mul(len as u64) / 1000)
}

/// How many segments of `segment` bytes `threads` threads decode ahead of the writing: a
/// thread's, and decoded segments not written yet up to the bytes asked for
/// ([`crate::DecodeOptions::stream_ahead`]), at least one. `NDT_DSLACK` (research) sets the bytes.
fn decode_ahead(threads: usize, segment: usize) -> usize {
    threads + threads.min(crate::tune::get("DSLACK", crate::asked_ahead()) / segment.max(1)).max(1)
}

/// Decodes the segments `next` reads (`segments` of `segment` bytes), in parallel, writing them
/// to `out` in order (the workers hashing the pages of `sign` in them). With `release`, the
/// bodies are a mapped delta's ([`Source::Mapped`]): each is given back once decoded, and the
/// decoders give back the parts they have read for the last time as they go.
/// The first segments of `segments`, read ahead of decoding while enough of them (twice the
/// threads that may decode them) to say how long a segment takes; their work; and the fault that
/// stopped the reading, if one did. None where the threads were asked for
/// ([`DecodeOptions::threads`]): their count does not depend on the work ([`crate::decode_threads`]),
/// and 16 threads asked for held 32 segments' bodies before the first worker started, also where
/// the system then started none (council round 4: Sol L1).
#[allow(clippy::disallowed_methods)] // at most twice the decoding threads' cap
fn read_ahead<'a>(
    next: &mut impl FnMut() -> io::Result<Option<Segment<'a>>>,
    segments: usize,
    sign: Option<&Signing<'_, '_>>,
) -> (VecDeque<Segment<'a>>, u64, Option<io::Error>) {
    let cap = if crate::asked_threads() == 0 { crate::decode_thread_cap(segments) } else { 1 };
    let (mut first, mut work) = (VecDeque::new(), 0u64);
    while cap > 1 && first.len() < segments.min(2 * cap) {
        match next() {
            Ok(Some(job)) => {
                work = work.saturating_add(crate::segment_work(job.1, &job.2, job.3)).saturating_add(hash_work(sign, job.3));
                first.push_back(job);
            }
            Ok(None) => break,
            Err(e) => return (first, work, Some(e)),
        }
    }
    (first, work, None)
}

#[allow(clippy::too_many_lines)]
fn decode_in_order<'a>(
    base: &[u8],
    mut next: impl FnMut() -> io::Result<Option<Segment<'a>>>,
    (out, lim): (&mut dyn Write, crate::Lim<'_>),
    (segments, segment): (usize, usize),
    sign: Option<&Signing<'_, '_>>,
    release: bool,
) -> io::Result<()> {
    // With a finite memory limit and Filter 8 streaming hashes, run segments sequentially so
    // `Signing::reserve` charges/releases deterministic hash memory on the coordinator without
    // reading ahead or racing worker takes (council r27, Astra F2).
    let limited_sign = lim.limited() && sign.is_some();
    // The first segments, read ahead, say how long a segment takes to decode. A fault met in
    // reading is named in its place, after the segments before it are decoded (as one thread
    // meets it), here and below.
    let (mut first, work, mut failed) = if limited_sign {
        (VecDeque::new(), 0, None)
    } else {
        read_ahead(&mut next, segments, sign)
    };
    let mut threads = if limited_sign { 1 } else { crate::decode_threads(segments, (first.len(), work)) };
    let mut next = move || match (first.pop_front(), failed.take()) {
        (Some(job), failed_later) => {
            failed = failed_later;
            Ok(Some(job))
        }
        (None, Some(e)) => Err(e),
        (None, None) => next(),
    };
    // Long base copies are left out of the decoded segments and written from the base, as
    // level 0's pieces (unless the workers hash the pages: they need the bytes).
    let holes = sign.is_none();
    if threads == 1 {
        let _scope = release.then(crate::ReleaseScope::new);
        let mut buffer = Vec::new();
        let mut at = 0usize;
        while let Some((cursor, layout, body, len, slice)) = next()? {
            let part = crate::decode_segment_output(&base[slice.clone()], &body, (layout, len, cursor), buffer, holes, lim)
                .map_err(invalid)?;
            if release {
                crate::release_input(&body);
            }
            if let Some(sign) = sign {
                for chunk in part.buf.chunks(1 << 20) {
                    sign.reserve(at, chunk.len(), lim).map_err(invalid)?;
                    out.write_all(chunk)?;
                    at += chunk.len();
                }
            } else {
                write_pieces(&mut *out, &part.pieces(&base[slice]))?;
            }
            buffer = part.buf;
        }
        return Ok(());
    }
    // Workers decode segments while this thread reads the delta and writes the decoded
    // segments in order: writing a 127 MB binary after each batch of segments, with the
    // workers idle, took as long as decoding it (L1 to a file 0.17 s, to /dev/null 0.09).
    let mut ahead = decode_ahead(threads, segment);
    let buffers = crate::Buffers::default();
    let (jobs, queue) = mpsc::channel::<(usize, usize, Segment<'a>)>();
    let queue = Mutex::new(queue);
    let starter = crate::sync::Workers::here();
    // A segment decoded: on a worker, or on this thread where the system starts none.
    let decode_job = |(k, at, (cursor, layout, body, len, slice)): (usize, usize, Segment<'a>)| {
        let part = crate::decode_segment_output(&base[slice.clone()], &body, (layout, len, cursor), buffers.take(), holes, lim);
        if release {
            crate::release_input(&body);
        }
        if let (Some(sign), Ok(part)) = (sign, &part) {
            sign.hash_inside(at, &part.buf, false);
        }
        (k, part.map(|p| (p, slice)))
    };
    std::thread::scope(|scope| -> io::Result<()> {
        // Dropped on any return, which ends the workers.
        let jobs = jobs;
        let decode_job = &decode_job;
        let (results, decoded) = mpsc::channel();
        // Workers start with the jobs, one per job up to `threads`: a delta of a few segments
        // spawned all of them (a 2.5 MB font in 3 segments: 16 threads, a third of its time).
        let mut workers = 0;
        let mut ready = std::collections::BTreeMap::new();
        let (mut sent, mut written, mut more, mut at) = (0, 0, true, 0);
        let mut failed = None;
        loop {
            while more && sent - written < ahead {
                match next().map_err(|e| failed = Some(e)) {
                    Err(()) | Ok(None) => more = false,
                    Ok(Some(job)) => {
                        if workers < threads {
                            let (queue, results, starter) = (&queue, results.clone(), &starter);
                            let asked = crate::asked();
                            #[cfg(test)]
                            let panic_on = TEST_WORKER_PANIC.get();
                            let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                                let _guard = PanicGuard(&results);
                                let _working = starter.enter();
                                let _threads = crate::ThreadsScope::new(asked);
                                let _scope = release.then(crate::ReleaseScope::new);
                                loop {
                                    let job = queue
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .recv();
                                    let Ok((k, at, segment)) = job else {
                                        break;
                                    };
                                    #[cfg(test)]
                                    assert_ne!(panic_on, Some(k), "injected decode worker panic on segment {k}");
                                    if results.send(Some(decode_job((k, at, segment)))).is_err() {
                                        break;
                                    }
                                }
                            });
                            // The system starts no more threads: those running take the
                            // segments (as far ahead as for them), or (none yet) this one, a
                            // segment at a time as on one thread.
                            if spawned.is_ok() {
                                workers += 1;
                            } else {
                                threads = workers;
                                ahead = if workers == 0 { 1 } else { decode_ahead(workers, segment) };
                            }
                        }
                        let len = job.3;
                        if workers == 0 {
                            let _scope = release.then(crate::ReleaseScope::new);
                            let (k, part) = decode_job((sent, at, job));
                            #[allow(clippy::disallowed_methods)] // one a segment decoded ahead: as far ahead as the threads
                            ready.insert(k, part);
                        } else {
                            // Workers only stop once the queue is dropped.
                            let _ = jobs.send((sent, at, job));
                        }
                        sent += 1;
                        at += len;
                    }
                }
            }
            if written == sent {
                return failed.map_or(Ok(()), Err);
            }
            while !ready.contains_key(&written) {
                let Some((k, part)) = decoded.recv().map_err(|_| invalid(Error::Corrupt))? else {
                    return Err(invalid(Error::Corrupt));
                };
                #[allow(clippy::disallowed_methods)] // one a segment decoded ahead: as far ahead as the threads
                ready.insert(k, part);
            }
            let part = ready.remove(&written).unwrap_or(Err(Error::Corrupt));
            let (part, slice) = part.map_err(invalid)?;
            write_pieces(&mut *out, &part.pieces(&base[slice]))?;
            buffers.give(part.buf);
            written += 1;
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A locator's table runs are walked [`crate::PROBES`] slots at most (C26, sweep W096/W097:
    /// crafted blocks of one slot made each insertion and lookup walk all of them): a block past
    /// such a run is neither entered nor found.
    #[test]
    fn locator_runs_are_walked_up_to_probes() {
        let window = noise(4096, 7);
        let h = block_hash(&window[..LOCATE_LEN]);
        let size = 1 << 12;
        let home = slot_of(h, size);
        let mut slots = vec![(0u64, 0u64); size];
        for d in 0..300 {
            slots[(home + d) % size] = (h ^ 1, 1);
        }
        let mut entered = slots.clone();
        enter(&mut entered, h, 0);
        assert!(entered == slots, "entered past the run");
        slots[(home + 300) % size] = (h, 1);
        let locator = Locator { base: &window, step: LOCATE_STEP, slots };
        assert_eq!(locator.find(&window, 0).0, None);
        // Within a run it is found.
        let mut slots = vec![(0u64, 0u64); size];
        enter(&mut slots, h, 0);
        assert_eq!(Locator { base: &window, step: LOCATE_STEP, slots }.find(&window, 0).0, Some(0));
    }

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

    /// A delta that ends early reports `Error::Truncated` (or `Corrupt`), as the in-memory
    /// decoders do, not the reader's own error.
    #[test]
    fn early_end_is_an_ndelta_error() {
        let base = noise(100_000, 7);
        let mut new = base.clone();
        new.extend_from_slice(&noise(50_000, 8));
        let delta = encode(&base[..], &new);
        let kind = |e: &io::Error| e.get_ref().and_then(|e| e.downcast_ref::<Error>()).copied();
        let e = decode_stream(&base, &[][..], io::sink(), DecodeOptions::default()).unwrap_err();
        assert_eq!(kind(&e), Some(Error::Truncated), "{e}");
        let e = decode_stream_mut(&mut base.clone(), &[][..], io::sink(), DecodeOptions::default()).unwrap_err();
        assert_eq!(kind(&e), Some(Error::Truncated), "{e}");
        for cut in [1, 2, delta.len() / 2, delta.len() - 1] {
            let e = decode_stream(&base, &delta[..cut], io::sink(), DecodeOptions::default()).unwrap_err();
            assert!(matches!(kind(&e), Some(Error::Truncated | Error::Corrupt)), "cut {cut}: {e}");
        }
    }

    /// Small stream/archive limits so unit tests exercise the windowed and archive-stream paths
    /// without multi-gigabyte inputs.
    const TEST_STREAM_LIMITS: crate::Limits = crate::Limits::new()
        .stream_window(Some(1 << 23))
        .stream_segment_log(20)
        .archive_stream_from(Some(1 << 22));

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
        encode_stream(&base, &new[..], new.len() as u64, &mut delta, Options::default().threads(2).limits(TEST_STREAM_LIMITS)).unwrap();
        assert!(delta.len() < 200_000, "{}", delta.len());
        let mut back = Vec::new();
        decode_stream(&base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
        assert!(back == new);
    }

    /// A zip of `files` (name, data, deflated?), with a central directory.
    #[cfg(feature = "containers")]
    #[allow(clippy::cast_possible_truncation)] // test files are small
    fn zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for &(name, data, deflated) in files {
            let at = out.len() as u32;
            let stored = if deflated {
                ndelta_deflate::zlib::deflate(data, ndelta_deflate::zlib::Settings::default())
            } else {
                data.to_vec()
            };
            let crc = data.iter().fold(0x811c_9dc5u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
            let mut fixed = vec![20, 0, 0, 0, if deflated { 8 } else { 0 }, 0, 0, 0, 0, 0];
            fixed.extend_from_slice(&crc.to_le_bytes());
            fixed.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
            fixed.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&fixed);
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&stored);
            central.extend_from_slice(b"PK\x01\x02\x14\x00");
            central.extend_from_slice(&fixed);
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&at.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    /// Each growth of a streaming encode against a zip failed in turn, as on a 32-bit target out of
    /// room ([`crate::grow::faults`]): the delta still decodes back (C21; C20 sweep N8: the index of
    /// the base's entries by name).
    #[cfg(feature = "containers")]
    #[test]
    fn failed_growths_give_deltas_that_decode_back() {
        use crate::grow::faults;
        let entries = |seed: u64| -> Vec<(String, Vec<u8>)> { (0..4u64).map(|k| (format!("e{k}.txt"), text(3000, seed + k))).collect() };
        let (b, n) = (entries(1), entries(2));
        let as_files = |e: &[(String, Vec<u8>)]| -> Vec<u8> { zip(&e.iter().map(|(name, data)| (name.as_str(), &data[..], true)).collect::<Vec<_>>()) };
        let (base, new) = (as_files(&b), as_files(&n));
        let options = Options::level(3).threads(1);
        let encode = || {
            let mut delta = Vec::new();
            encode_stream(&base, &new[..], new.len() as u64, &mut delta, options).unwrap();
            delta
        };
        faults::fail(usize::MAX);
        let _ = encode();
        let (growths, _) = faults::seen();
        assert!(growths > 0);
        for k in 0..growths {
            faults::fail(k);
            let delta = encode();
            faults::fail(usize::MAX);
            let mut back = Vec::new();
            decode_stream(&base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
            assert!(back == new, "growth {k}");
        }
    }

    /// Text of numbered lines of pseudo-random words.
    fn text(lines: usize, seed: u64) -> Vec<u8> {
        let words = noise(lines * 8, seed);
        let mut out = Vec::new();
        for (k, w) in words.chunks(8).enumerate() {
            out.extend_from_slice(format!("{k}: ").as_bytes());
            for &b in w {
                out.extend_from_slice(["alpha ", "beta ", "gamma ", "delta ", "kernel ", "zip "][usize::from(b) % 6].as_bytes());
            }
            out.push(b'\n');
        }
        out
    }

    /// A zip stream whose deflated text entry changed: the entry is expanded against its
    /// counterpart (an archive group), and the delta is far smaller than without it.
    /// Light edits of a large text, written with long base copies as holes, give what decoding
    /// in memory gives, also where copies from the new data reach back over holes.
    #[test]
    #[allow(clippy::manual_assert_eq)] // the data is megabytes
    fn holed_decodes_write_what_memory_decodes_rebuild() {
        let base = text(20_000, 7);
        let fresh = text(300, 8).to_ascii_uppercase();
        let mut new = base.clone();
        new.splice(700_000..700_000, fresh.iter().copied());
        new[500_000] = b'#';
        new.splice(100_000..100_000, fresh.iter().copied());
        new.drain(300_000..300_200);
        for level in [1, 2, 3, 5, 6] {
            let delta = crate::encode_one(&base, &new, Options::level(level));
            let mut back = Vec::new();
            decode_stream(&base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
            assert!(back == new, "level {level}");
            assert!(crate::decode(&base[..], &delta).unwrap() == new, "level {level}");
        }
    }

    #[test]
    #[cfg(feature = "containers")]
    #[allow(clippy::manual_assert_eq)] // the data is megabytes
    fn changed_zip_entry_is_expanded_in_a_stream() {
        let (left, right) = (noise(3 << 20, 1), noise(2 << 20, 2));
        let old_text = text(60_000, 3);
        let mut new_text = old_text.clone();
        new_text.splice(500_000..500_000, b"a few new words here\n".iter().copied());
        new_text[1_200_000] = b'#';
        // The same name, and a new version's name (matched by its place in the directory).
        for name in ["notes-1.txt", "notes-2.txt"] {
            let base = zip(&[("left.bin", &left, false), ("notes-1.txt", &old_text, true), ("right.bin", &right, false)]);
            let new = zip(&[("left.bin", &left, false), (name, &new_text, true), ("right.bin", &right, false)]);
            let encode = |options: Options| {
                let mut delta = Vec::new();
                encode_stream(&base, &new[..], new.len() as u64, &mut delta, options.threads(2).limits(TEST_STREAM_LIMITS)).unwrap();
                delta
            };
            let with = encode(Options::default());
            let without = encode(Options::default().containers(false));
            let mut back = Vec::new();
            decode_stream(&base, &with[..], &mut back, DecodeOptions::default()).unwrap();
            assert!(back == new);
            assert!(crate::decode(&base, &with).unwrap() == new);
            assert!(with.len() * 20 < without.len(), "{name}: {} vs {}", with.len(), without.len());
        }
    }

    #[test]
    #[cfg(feature = "containers")]
    #[allow(clippy::manual_assert_eq)] // the data is megabytes
    fn changed_stored_zip_entry_is_coded_as_a_group() {
        let (left, right) = (noise(3 << 20, 4), noise(2 << 20, 5));
        let old_text = text(60_000, 6);
        let mut new_text = old_text.clone();
        new_text.splice(700_000..700_000, b"inserted words\n".iter().copied());
        new_text.drain(1_500_000..1_500_100);
        let base = zip(&[("left.bin", &left, false), ("notes-1.txt", &old_text, false), ("right.bin", &right, false)]);
        let new = zip(&[("left.bin", &left, false), ("notes-2.txt", &new_text, false), ("right.bin", &right, false)]);
        let encode = |options: Options| {
            let mut delta = Vec::new();
            encode_stream(&base, &new[..], new.len() as u64, &mut delta, options.threads(2).limits(TEST_STREAM_LIMITS)).unwrap();
            delta
        };
        let (with, without) = (encode(Options::default()), encode(Options::default().containers(false)));
        let mut back = Vec::new();
        decode_stream(&base, &with[..], &mut back, DecodeOptions::default()).unwrap();
        assert!(back == new);
        assert!(crate::decode(&base, &with).unwrap() == new);
        // Near ties either way since copies to the end need no length (here 120 vs 115: the
        // plain delta's segments each end with such a copy, which costs no bits).
        assert!(with.len() <= without.len() + 8, "{} vs {}", with.len(), without.len());
        // In memory the archive takes the same path (it is above `TEST_STREAM_LIMITS`'s
        // `archive_stream_from`).
        let options = Options::default().threads(2).limits(TEST_STREAM_LIMITS);
        assert!(crate::encode_one(&base, &new, options) == with);
        assert!(crate::encode_with_mut(&mut base.clone(), &mut new.clone(), options) == with);
    }

    /// The decoded bytes held ahead of the writing follow [`DecodeOptions::stream_ahead`]: a
    /// segment more a thread at the most, one at the least; the xz memory reaches the decode.
    #[test]
    fn decode_settings_reach_the_decode() {
        let ahead = |options: DecodeOptions| options.run(|_| decode_ahead(4, 1 << 20));
        assert_eq!(ahead(DecodeOptions::new()), 8);
        assert_eq!(ahead(DecodeOptions::new().stream_ahead(Some(2 << 20))), 6);
        assert_eq!(ahead(DecodeOptions::new().stream_ahead(Some(0))), 5);
        assert_eq!(ahead(DecodeOptions::new().stream_ahead(None)), 8);
        assert_eq!(DecodeOptions::new().run(|_| decode_ahead(4, 64 << 20)), 5);
        assert_eq!(DecodeOptions::new().stream_ahead(None).run(|_| decode_ahead(4, 64 << 20)), 8);
        assert_eq!(DecodeOptions::new().xz_memory(Some(5 << 30)).run(|_| crate::asked_xz_memory()), 5 << 30);
        assert_eq!(DecodeOptions::new().xz_memory(Some((5 << 20) + 9)).run(|_| crate::asked_xz_memory()), 5 << 20);
        assert_eq!(DecodeOptions::new().xz_memory(None).run(|_| crate::asked_xz_memory()), usize::MAX);
        assert_eq!(crate::asked_xz_memory(), crate::limits::XZ_MEMORY);
        // The thread count keeps its own value beside it.
        assert_eq!(DecodeOptions::new().threads(7).xz_memory(None).run(|_| crate::asked_threads()), 7);
    }

    /// The xz memory reaches the decode's worker threads, and container decodes wherever they
    /// run: a streamed zip whose changed entry is a container group, decoded on several threads,
    /// as a stream and in memory.
    #[test]
    #[cfg(feature = "containers")]
    #[allow(clippy::manual_assert_eq)] // the data is megabytes
    fn decode_settings_reach_the_workers() {
        let (left, right) = (noise(3 << 20, 1), noise(2 << 20, 2));
        let old_text = text(60_000, 3);
        let mut new_text = old_text.clone();
        new_text.splice(500_000..500_000, b"a few new words here\n".iter().copied());
        let base = zip(&[("left.bin", &left, false), ("notes-1.txt", &old_text, true), ("right.bin", &right, false)]);
        let new = zip(&[("left.bin", &left, false), ("notes-1.txt", &new_text, true), ("right.bin", &right, false)]);
        let mut delta = Vec::new();
        encode_stream(&base, &new[..], new.len() as u64, &mut delta, Options::default().threads(2).limits(TEST_STREAM_LIMITS)).unwrap();
        let options = DecodeOptions::new().threads(4).xz_memory(Some(12 << 20));
        let seen = |decode: &dyn Fn()| {
            let start = crate::container::SEEN_XZ_MEMORY.lock().unwrap().len();
            decode();
            let guard = crate::container::SEEN_XZ_MEMORY.lock().unwrap();
            let recent = &guard[start..];
            // Where it runs depends on timing; it gets the setting either way. (Other tests may
            // decode containers meanwhile, with the default, so we scan from our snapshot.)
            assert!(recent.iter().any(|&(_, memory)| memory == 12 << 20), "{recent:?}");
        };
        // The threads a decode starts get it: jobs on them see it, and some run elsewhere.
        let jobs = options.run(|_| crate::sync::run_all((0..4).map(|_| || (std::thread::current().id(), crate::asked_xz_memory())).collect()));
        let barrier = std::sync::Barrier::new(4);
        let indexed = options.run(|_| {
            parallel(16, 4, |i| {
                // Force all four threads (main + 3 workers) onto indices 0..4 deterministically.
                if crate::sync::THREADS && i < 4 {
                    barrier.wait();
                }
                (std::thread::current().id(), crate::asked_xz_memory())
            })
        });
        for on in [jobs, indexed] {
            if crate::sync::THREADS {
                assert!(on.iter().any(|&(thread, _)| thread != std::thread::current().id()));
            }
            assert!(on.iter().all(|&(_, memory)| memory == 12 << 20), "{on:?}");
        }
        seen(&|| {
            let mut back = Vec::new();
            decode_stream(&base, &delta[..], &mut back, options).unwrap();
            assert!(back == new);
        });
        seen(&|| assert!(crate::decode_with(&base, &delta, options).unwrap() == new));
    }

    /// The stream encoder's limits ([`crate::Limits`]) change what it writes: no expanded entry
    /// past `archive_max_plain`, archives in memory not streamed without `archive_stream_from`,
    /// other segment sizes, a windowed base past `stream_window`.
    #[test]
    #[cfg(feature = "containers")]
    #[allow(clippy::manual_assert_eq)] // the data is megabytes
    fn stream_limits_change_the_stream() {
        use crate::Limits;
        let (left, right) = (noise(3 << 20, 4), noise(2 << 20, 5));
        let old_text = text(60_000, 6);
        let mut new_text = old_text.clone();
        new_text.splice(700_000..700_000, b"inserted words\n".iter().copied());
        let base = zip(&[("left.bin", &left, false), ("notes-1.txt", &old_text, true), ("right.bin", &right, false)]);
        let new = zip(&[("left.bin", &left, false), ("notes-1.txt", &new_text, true), ("right.bin", &right, false)]);
        let encode = |limits: Limits| {
            let mut delta = Vec::new();
            encode_stream(&base, &new[..], new.len() as u64, &mut delta, Options::default().threads(2).limits(limits)).unwrap();
            let mut back = Vec::new();
            decode_stream(&base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
            assert!(back == new);
            delta
        };
        let default = encode(TEST_STREAM_LIMITS);
        let unexpanded = encode(TEST_STREAM_LIMITS.archive_max_plain(1 << 20));
        assert!(default.len() * 20 < unexpanded.len(), "{} vs {}", default.len(), unexpanded.len());
        let larger = encode(TEST_STREAM_LIMITS.stream_segment_log(21));
        assert!(larger != default);
        let in_memory = |limits: Limits| crate::encode_one(&base, &new, Options::default().threads(2).limits(limits));
        assert!(in_memory(TEST_STREAM_LIMITS) == default);
        let whole = in_memory(TEST_STREAM_LIMITS.archive_stream_from(None));
        assert!(whole != default);
        assert!(crate::decode(&base, &whole).unwrap() == new);
        // Segments of 64 KiB: rounds of new data span 2 MiB; a 1 MiB window then places windows
        // of the 6 MiB base around it, where the whole base is indexed by default.
        let small = Limits::new().stream_segment_log(16);
        let mut text_base = text(100_000, 9);
        text_base.truncate(6 << 20);
        let mut text_new = text_base.clone();
        text_new.splice(4_000_000..4_000_000, b"a few new words\n".iter().copied());
        text_new.extend_from_slice(&text_base[..300_000]);
        let streamed = |limits: Limits| {
            let mut delta = Vec::new();
            encode_stream(&text_base, &text_new[..], text_new.len() as u64, &mut delta, Options::level(1).threads(2).limits(limits)).unwrap();
            assert!(crate::decode(&text_base, &delta).unwrap() == text_new);
            delta
        };
        assert!(streamed(small) != streamed(small.stream_window(Some(1 << 20))));
    }

    /// An ELF64 image: a RELA table of `(offset, addend)` entries, `filler`, the section headers.
    fn elf(entries: &[(u64, u64)], filler: &[u8]) -> Vec<u8> {
        let table = 0x100;
        let mut data = vec![0u8; table];
        data[..6].copy_from_slice(b"\x7fELF\x02\x01");
        for &(offset, addend) in entries {
            for v in [offset, 8, addend] {
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        let size = data.len() - table;
        data.extend_from_slice(filler);
        let shoff = data.len();
        data[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        data[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
        data[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes());
        let mut header = [0u8; 0x40];
        data.extend_from_slice(&header);
        header[4..8].copy_from_slice(&4u32.to_le_bytes());
        header[0x18..0x20].copy_from_slice(&(table as u64).to_le_bytes());
        header[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
        header[0x38..0x40].copy_from_slice(&24u64.to_le_bytes());
        data.extend_from_slice(&header);
        data
    }

    /// A filtered executable in segments decodes from a stream as in memory, the filter undone
    /// while the segments decode (the section headers it needs last), on one thread and several;
    /// the base comes back as it was.
    #[test]
    fn filtered_segments_are_undone_while_decoded() {
        let entries: Vec<(u64, u64)> = (0..3000u64).map(|k| (0x10_0000 + 8 * k, 0x40_0000 + 48 * k)).collect();
        let moved: Vec<(u64, u64)> = entries.iter().map(|&(o, a)| (o + 64, a + 4096)).collect();
        let filler = noise(6 << 20, 7);
        let mut changed = filler.clone();
        changed.splice(3 << 20..3 << 20, noise(5000, 8));
        changed[5 << 20..(5 << 20) + 300].copy_from_slice(&noise(300, 9));
        let (base, new) = (elf(&entries, &filler), elf(&moved, &changed));
        let delta = crate::encode_with(&base[..], &new, Options::level(1).threads(2));
        let (_, inner) = filter::split(&delta[1..]).unwrap();
        assert_eq!(delta[0], filter::FILTER_BYTE);
        assert_eq!((crate::read_varint(inner).unwrap().0 >> 2) & 3, crate::LAYOUT_SEGMENTED);
        for threads in [1, 3, 0] {
            let (mut back, mut changing) = (Vec::new(), base.clone());
            decode_stream_mut(&mut changing, &delta[..], &mut back, DecodeOptions::default().threads(threads)).unwrap();
            assert!(back == new && changing == base, "{threads} threads");
        }
        let mut reused = Vec::with_capacity(2 * new.len());
        let at = reused.as_ptr();
        crate::Decoder::new().decode_into(&base[..], &delta, DecodeOptions::default().max_output(new.len()), &mut reused).unwrap();
        assert!(reused == new && core::ptr::eq(reused.as_ptr(), at));
    }

    #[test]
    fn signed_data_is_hashed_while_decoded() {
        let entries: Vec<(u64, u64)> = (0..3000u64).map(|k| (0x10_0000 + 8 * k, 0x40_0000 + 48 * k)).collect();
        let moved: Vec<(u64, u64)> = entries.iter().map(|&(o, a)| (o + 64, a + 4096)).collect();
        let filler = noise(6 << 20, 7);
        let mut changed = filler.clone();
        changed.splice(3 << 20..3 << 20, noise(5000, 8));
        let (base, new) = (elf(&entries, &filler), elf(&moved, &changed));
        // Tables at odd offsets (start, lim, gap to the slots, page log): pages across
        // segments, pages of the relocation table the undoing changes, 4 and 64 KiB pages,
        // slots across segments.
        let large = [1000, 5 << 19, (3 << 19) - 2000, 12, (4 << 20) + 30_000, 3 << 19, 0, 16];
        let (small_base, small_new) = (noise(300_000, 1), [noise(1000, 2), noise(300_000, 1)].concat());
        for (base, new, level, table) in [
            (&base, &new, 1, &large[..]),
            (&filler, &changed, 1, &large[..]),
            (&small_base, &small_new, 3, &[100, 200_000, 10, 12][..]),
        ] {
            let mut head = Vec::new();
            write_varint(&mut head, table.len() as u64 / 4);
            for &v in table {
                write_varint(&mut head, v);
            }
            let (tables, _) = crate::codesign::read(&head).unwrap();
            let mut zeroed = new.clone();
            crate::codesign::zero(&mut zeroed, &tables);
            let mut delta = vec![filter::FILTER_BYTE, 8];
            crate::codesign::write(&tables, &mut delta);
            delta.extend_from_slice(&crate::encode_with(&base[..], &zeroed, Options::level(level).threads(2)));
            let whole = crate::decode_one(base, &delta, crate::Lim::none(usize::MAX)).unwrap();
            assert!(whole != zeroed && whole.len() == zeroed.len());
            for threads in [1, 3, 0] {
                let (mut back, mut changing) = (Vec::new(), base.clone());
                decode_stream_mut(&mut changing, &delta[..], &mut back, DecodeOptions::default().threads(threads)).unwrap();
                assert!(back == whole && changing == *base, "{threads} threads, {} bytes", new.len());
            }
        }
    }

    /// `encode_stream` at level 0 does not expand ZIP archive groups even when `containers(true)`
    /// is set (2-encoder nit #7).
    #[cfg(feature = "containers")]
    #[test]
    fn level_zero_stream_does_not_expand_zip_entries() {
        let old_text = text(4000, 12);
        let mut new_text = old_text.clone();
        new_text.splice(50_000..50_000, b"inserted line\n".iter().copied());
        let pad = noise(100_000, 3);
        let base = zip(&[("pad.bin", &pad, false), ("notes.txt", &old_text, true)]);
        let new = zip(&[("pad.bin", &pad, false), ("notes.txt", &new_text, true)]);
        let lim = crate::Limits::new().stream_segment_log(16);
        assert!(new.len() >= lim.min_streamed());
        let run = |containers: bool| {
            let mut delta = Vec::new();
            let opts = Options::level(0).containers(containers).threads(1).limits(lim);
            encode_stream(&base, &new[..], new.len() as u64, &mut delta, opts).unwrap();
            let mut back = Vec::new();
            decode_stream(&base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
            assert_eq!(back, new);
            delta
        };
        assert_eq!(run(true), run(false), "level 0 encode_stream must not expand zip entries");
    }

    /// Crafted ZIP64 local and central headers (wrapping `at + len + compressed`, wrapping
    /// `base_header + base_len`, `data_end` near `usize::MAX`, or `data_end > total`) must neither
    /// panic, infinite-loop, nor fail to round-trip (release review 1 RB-3 / review 2 #3).
    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    fn hostile_zip64_headers_stream_and_round_trip() {
        let local_zip64 = |name: &[u8], crc: u32, compressed: u64, size: u64| -> Vec<u8> {
            let mut h = Vec::new();
            h.extend_from_slice(b"PK\x03\x04");
            h.extend_from_slice(&45u16.to_le_bytes()); // version
            h.extend_from_slice(&0u16.to_le_bytes()); // flags
            h.extend_from_slice(&0u16.to_le_bytes()); // method = stored
            h.extend_from_slice(&0u32.to_le_bytes()); // time/date
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&u32::MAX.to_le_bytes());
            h.extend_from_slice(&u32::MAX.to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&20u16.to_le_bytes()); // zip64 extra len
            h.extend_from_slice(name);
            h.extend_from_slice(&1u16.to_le_bytes());
            h.extend_from_slice(&16u16.to_le_bytes());
            h.extend_from_slice(&size.to_le_bytes());
            h.extend_from_slice(&compressed.to_le_bytes());
            h
        };
        let make_base = |header_at: usize, name: &[u8], crc: u32, compressed: u64, size: u64| -> Vec<u8> {
            let mut base = vec![0x22u8; 256 << 10];
            // Put a minimal valid local header at `header_at` (len = 30 + name.len()).
            let mut lh = Vec::new();
            lh.extend_from_slice(b"PK\x03\x04");
            lh.extend_from_slice(&20u16.to_le_bytes());
            lh.extend_from_slice(&0u16.to_le_bytes());
            lh.extend_from_slice(&0u16.to_le_bytes());
            lh.extend_from_slice(&0u32.to_le_bytes());
            lh.extend_from_slice(&crc.to_le_bytes());
            lh.extend_from_slice(&0u32.to_le_bytes());
            lh.extend_from_slice(&0u32.to_le_bytes());
            lh.extend_from_slice(&(name.len() as u16).to_le_bytes());
            lh.extend_from_slice(&0u16.to_le_bytes());
            lh.extend_from_slice(name);
            base[header_at..header_at + lh.len()].copy_from_slice(&lh);
            // Central directory entry with ZIP64 fields for size/compressed/header.
            let cd_off = base.len();
            let mut cd = Vec::new();
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&u32::MAX.to_le_bytes());
            cd.extend_from_slice(&u32::MAX.to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&28u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal
            cd.extend_from_slice(&0u32.to_le_bytes()); // external
            cd.extend_from_slice(&u32::MAX.to_le_bytes()); // local header offset -> zip64
            cd.extend_from_slice(name);
            cd.extend_from_slice(&1u16.to_le_bytes());
            cd.extend_from_slice(&24u16.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&compressed.to_le_bytes());
            cd.extend_from_slice(&(header_at as u64).to_le_bytes());
            let cd_len = cd.len();
            base.extend_from_slice(&cd);
            // EOCD
            base.extend_from_slice(b"PK\x05\x06");
            base.extend_from_slice(&0u16.to_le_bytes());
            base.extend_from_slice(&0u16.to_le_bytes());
            base.extend_from_slice(&1u16.to_le_bytes());
            base.extend_from_slice(&1u16.to_le_bytes());
            base.extend_from_slice(&(cd_len as u32).to_le_bytes());
            base.extend_from_slice(&(cd_off as u32).to_le_bytes());
            base.extend_from_slice(&0u16.to_le_bytes());
            base
        };

        let limits = crate::Limits::new().stream_segment_log(16).archive_stream_from(Some(1 << 17));
        let options = Options::level(3).threads(2).limits(limits);
        let check_pair = |label: &str, base: &[u8], new: &[u8]| {
            let mut delta = Vec::new();
            encode_stream(base, new, new.len() as u64, &mut delta, options).unwrap();
            let mut back = Vec::new();
            decode_stream(base, &delta[..], &mut back, DecodeOptions::default()).unwrap();
            assert!(back == new, "{label}: encode_stream round trip");
            let mem = crate::encode_with(base, new, options);
            assert!(crate::decode(base, &mem).as_deref() == Ok(new), "{label}: encode_with round trip");
        };

        // 1. Local header at 0 (len = 51) with compressed = u64::MAX - 50 -> wraps to 0 (infinite loop / overflow).
        let base_ok = make_base(0, b"a", 1, 8192, 8192);
        let mut new_wrap = vec![0x33u8; 256 << 10];
        let h_wrap = local_zip64(b"a", 2, u64::MAX - 50, 8192);
        assert_eq!(h_wrap.len(), 51);
        new_wrap[..51].copy_from_slice(&h_wrap);
        check_pair("local_wrap_to_zero", &base_ok, &new_wrap);

        // 2. Base central directory wraps base_header + base_len to 0 <= base.len() -> OOB slice in archive_group.
        let base_head_at = 200_000usize;
        let base_wrap = make_base(base_head_at, b"a", 1, (usize::MAX - base_head_at - 30) as u64, 8192);
        let mut new_normal = vec![0x44u8; 256 << 10];
        let h_norm = local_zip64(b"a", 2, 16_384, 16_384);
        new_normal[..h_norm.len()].copy_from_slice(&h_norm);
        check_pair("base_header_len_wrap", &base_wrap, &new_normal);

        // 3. Local header with data_end near usize::MAX -> overflows group.end + segment / next_multiple_of.
        let mut new_near_max = vec![0x55u8; 256 << 10];
        let h_max = local_zip64(b"a", 2, (usize::MAX - 61) as u64, 8192);
        new_near_max[..h_max.len()].copy_from_slice(&h_max);
        check_pair("local_near_usize_max", &base_ok, &new_near_max);

        // 4. Local header claiming compressed > total (must not plan or buffer past total).
        let mut new_past_eof = vec![0x66u8; 256 << 10];
        let h_eof = local_zip64(b"a", 2, 10 << 20, 8192);
        new_past_eof[..h_eof.len()].copy_from_slice(&h_eof);
        check_pair("local_past_total", &base_ok, &new_past_eof);
    }

    /// A worker panic or panicking writer during parallel `decode_in_order` or `undo_in_order`
    /// must unwind cleanly rather than deadlocking on `decoded.recv()` (1-safety RB-7).
    #[test]
    fn worker_and_writer_panics_do_not_deadlock() {
        struct PanicOnWrite(usize);
        impl Write for PanicOnWrite {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                assert_ne!(self.0, 0, "injected writer panic");
                self.0 -= 1;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct ResetPanic;
        impl Drop for ResetPanic {
            fn drop(&mut self) {
                TEST_WORKER_PANIC.set(None);
            }
        }

        // 1 MiB of noise across 16 x 64 KiB segments so `decode_threads` spawns >= 2 workers.
        let base = noise(1 << 20, 41);
        let new = noise(1 << 20, 42);
        let limits = crate::Limits::new().stream_segment_log(16);
        let mut seg = Vec::new();
        encode_stream(&base, &new[..], new.len() as u64, &mut seg, Options::level(3).threads(2).limits(limits)).unwrap();
        let decode_opts = DecodeOptions::default().threads(2);

        // 1. Worker panic in `decode_in_order` (threads >= 2).
        {
            let _reset = ResetPanic;
            TEST_WORKER_PANIC.set(Some(1));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = decode_stream(&base, &seg[..], io::sink(), decode_opts);
            }));
            assert!(res.is_err(), "decode_in_order worker panic must propagate");
        }

        // 2. Worker panic in `undo_in_order` (in-place filter wrapping segmented delta, threads >= 2).
        let mut filtered = Vec::with_capacity(2 + seg.len());
        filtered.extend_from_slice(&[filter::FILTER_BYTE, 1]);
        filtered.extend_from_slice(&seg);
        {
            let _reset = ResetPanic;
            TEST_WORKER_PANIC.set(Some(1));
            let mut base_mut = base.clone();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = decode_stream_mut(&mut base_mut, &filtered[..], io::sink(), decode_opts);
            }));
            assert!(res.is_err(), "undo_in_order worker panic must propagate");
            assert!(base_mut == base, "InPlace must restore base even after worker panic");
        }

        // 3. Panicking `Write` sink in both `decode_in_order` and `undo_in_order`.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = decode_stream(&base, &seg[..], PanicOnWrite(1), decode_opts);
        }));
        assert!(res.is_err(), "decode_in_order writer panic must propagate");

        let mut base_mut = base.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = decode_stream_mut(&mut base_mut, &filtered[..], PanicOnWrite(0), decode_opts);
        }));
        assert!(res.is_err(), "undo_in_order writer panic must propagate");
        assert!(base_mut == base, "InPlace must restore base after writer panic");
    }

    /// Segmented ELF64 Filter 11 + addends undo must short-circuit `Decoded::read` after the
    /// first missing byte, bound repeated `Undo::plan` retries before falling back to whole-output
    /// undo, and check table/section overlaps without a quadratic scan (council r21, Astra E1).
    #[test]
    fn segmented_elf_undo_plan_bounds_retries_and_overlap_checks() {
        // 41 x 64 KiB segments (2.56 MiB): ELF64 headers span segments 0..2, RELA + writable
        // sections live in segment 2, and a 38-segment string table starts at segment 3 with
        // section headers `0..38` pointing to distinct segments `j * 65536` (> 32 retry cap).
        const SEG: usize = 65_536;
        const SEGS: usize = 41;
        const N_RELA: usize = 512;
        const N_DATA: usize = 512;
        const N_SHDR: usize = N_RELA + N_DATA + 1;
        let mut elf = vec![0u8; SEGS * SEG];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // x86-64
        elf[0x28..0x30].copy_from_slice(&64u64.to_le_bytes()); // e_shoff
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        elf[0x3c..0x3e].copy_from_slice(&u16::try_from(N_SHDR).unwrap().to_le_bytes()); // e_shnum
        elf[0x3e..0x40].copy_from_slice(&u16::try_from(N_SHDR - 1).unwrap().to_le_bytes()); // e_shstrndx

        let rela_base = 2 * SEG;
        for i in 0..N_RELA {
            let sh = 64 + i * 64;
            if i < 38 {
                elf[sh..sh + 4].copy_from_slice(&u32::try_from(i * SEG).unwrap().to_le_bytes());
            }
            elf[sh + 4..sh + 8].copy_from_slice(&4u32.to_le_bytes()); // SHT_RELA
            elf[sh + 0x18..sh + 0x20].copy_from_slice(&((rela_base + i * 24) as u64).to_le_bytes());
            elf[sh + 0x20..sh + 0x28].copy_from_slice(&24u64.to_le_bytes());
            elf[sh + 0x38..sh + 0x40].copy_from_slice(&24u64.to_le_bytes());
        }
        let data_base = rela_base + N_RELA * 24;
        for i in 0..N_DATA {
            let sh = 64 + (N_RELA + i) * 64;
            elf[sh + 4..sh + 8].copy_from_slice(&1u32.to_le_bytes()); // SHT_PROGBITS
            elf[sh + 8..sh + 16].copy_from_slice(&1u64.to_le_bytes()); // SHF_WRITE
            elf[sh + 0x10..sh + 0x18].copy_from_slice(&((0x10000 + i * 8) as u64).to_le_bytes());
            elf[sh + 0x18..sh + 0x20].copy_from_slice(&((data_base + i * 8) as u64).to_le_bytes());
            elf[sh + 0x20..sh + 0x28].copy_from_slice(&8u64.to_le_bytes());
        }
        // Final section: 38-segment string table starting at segment 3 (all NULs).
        let sh_str = 64 + (N_SHDR - 1) * 64;
        elf[sh_str + 4..sh_str + 8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        elf[sh_str + 0x18..sh_str + 0x20].copy_from_slice(&((3 * SEG) as u64).to_le_bytes());
        elf[sh_str + 0x20..sh_str + 0x28].copy_from_slice(&((38 * SEG) as u64).to_le_bytes());
        // Put one active R_X86_64_RELATIVE relocation + target word so undo actually rewrites bytes.
        elf[rela_base..rela_base + 8].copy_from_slice(&0x10000u64.to_le_bytes());
        elf[rela_base + 8..rela_base + 16].copy_from_slice(&8u64.to_le_bytes());
        elf[rela_base + 16..rela_base + 24].copy_from_slice(&0x1234u64.to_le_bytes());
        elf[data_base..data_base + 8].copy_from_slice(&0x0000_0055u64.to_le_bytes());

        // Direct check: `Decoded::read` short-circuits once a missing byte is recorded, and
        // `Undo::plan` succeeds cleanly when all bytes are present (and declines if a section
        // overlaps a table).
        let choice = filter::Choice { filter: filter::ELF_TABLES | (filter::ADDENDS << 1), go: [0, 0] };
        let starts: Vec<usize> = (0..SEGS).map(|k| k * SEG).collect();
        let mut ready = std::collections::BTreeMap::new();
        ready.insert(0, elf[0..SEG].to_vec());
        ready.insert(1, elf[SEG..2 * SEG].to_vec());
        let view = Decoded { ready: &ready, seen: &[0, 1], starts: &starts, size: elf.len(), missing: core::cell::Cell::new(None) };
        let _ = filter::Undo::plan(choice, &view);
        assert_eq!(view.missing.get(), Some(3 * SEG));
        // A read into an already-present segment must short-circuit once `missing` is set.
        assert_eq!(filter::Bytes::read::<4>(&view, 0), None);

        assert!(filter::Undo::plan(choice, &elf[..]).is_some());
        let mut overlapping = elf.clone();
        // Point writable section 0 onto RELA section 0 -> `partition_point` detects overlap.
        let sh_d0 = 64 + N_RELA * 64;
        overlapping[sh_d0 + 0x18..sh_d0 + 0x20].copy_from_slice(&(rela_base as u64).to_le_bytes());
        assert!(filter::Undo::plan(choice, &overlapping[..]).is_none());

        // Build exact segmented delta wrapped in `20 4b` (Filter 11 + new-side addends):
        // empty base, 41 archive-group segments of 65,536 bytes each (`00 05 00 0c 00 00` + data).
        let mut delta = vec![filter::FILTER_BYTE, u8::try_from(choice.filter).unwrap()];
        segmented_header(&mut delta, 0, elf.len() as u64);
        delta.push(16); // segment_log = 16 (64 KiB)
        let word = ((SEG as u64 + 6) << 2) | 2;
        for k in 0..SEGS {
            write_varint(&mut delta, 0); // cursor = 0
            write_varint(&mut delta, word);
            write_varint(&mut delta, 1); // units = 1
            write_varint(&mut delta, 2); // layout = 2 (archive group)
            delta.extend_from_slice(&[0x00, 0x05, 0x00, 0x0c, 0x00, 0x00]);
            delta.extend_from_slice(&elf[k * SEG..(k + 1) * SEG]);
        }

        let expected = crate::decode(&[] as &[u8], &delta).unwrap();
        assert_eq!(u64::from_le_bytes(expected[data_base..data_base + 8].try_into().unwrap()), 0x1289);
        for threads in [1, 2] {
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            let written = decode_stream_mut(&mut empty_base, &delta[..], &mut out, DecodeOptions::default().threads(threads)).unwrap();
            assert_eq!(written, expected.len() as u64);
            assert_eq!(out, expected);
            assert_eq!(TEST_UNDO_STATS.get(), (32, Some(false)), "cap must fire identically on {threads} threads");
        }
    }

    struct ClearHold;
    impl Drop for ClearHold {
        fn drop(&mut self) {
            TEST_HOLD_SEGMENT.set(None);
        }
    }

    /// Large multi-threaded ELF decodes whose section headers lie in the last segment must keep
    /// incremental undo instead of burning the 32-segment cap while waiting for an in-flight
    /// header segment (council r22, Opus E1 / Neon E1).
    #[test]
    fn undo_in_order_keeps_incremental_on_many_threads_with_trailing_shdrs() {
        const SEG: usize = 65_536;
        const SEGS: usize = 40;
        let mut elf = vec![0u8; SEGS * SEG];
        let shstr_off = (SEGS - 2) * SEG;
        let shdr_off = (SEGS - 1) * SEG;
        let rela_off = SEG;
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // x86-64
        elf[0x28..0x30].copy_from_slice(&(shdr_off as u64).to_le_bytes());
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes()); // null + RELA + shstrtab
        elf[0x3e..0x40].copy_from_slice(&2u16.to_le_bytes());
        // Section 1: SHT_RELA at segment 1 with 2 entries.
        let sh1 = shdr_off + 64;
        elf[sh1 + 4..sh1 + 8].copy_from_slice(&4u32.to_le_bytes());
        elf[sh1 + 0x18..sh1 + 0x20].copy_from_slice(&(rela_off as u64).to_le_bytes());
        elf[sh1 + 0x20..sh1 + 0x28].copy_from_slice(&48u64.to_le_bytes());
        elf[sh1 + 0x38..sh1 + 0x40].copy_from_slice(&24u64.to_le_bytes());
        // Section 2: SHT_STRTAB at segment 38.
        let sh2 = shdr_off + 128;
        elf[sh2 + 4..sh2 + 8].copy_from_slice(&3u32.to_le_bytes());
        elf[sh2 + 0x18..sh2 + 0x20].copy_from_slice(&(shstr_off as u64).to_le_bytes());
        elf[sh2 + 0x20..sh2 + 0x28].copy_from_slice(&16u64.to_le_bytes());
        // Non-trivial RELA entries so undo rewrites bytes.
        elf[rela_off..rela_off + 8].copy_from_slice(&0x100u64.to_le_bytes());
        elf[rela_off + 24..rela_off + 32].copy_from_slice(&0x20u64.to_le_bytes());

        let mut delta = vec![filter::FILTER_BYTE, u8::try_from(filter::ELF_TABLES).unwrap()];
        segmented_header(&mut delta, 0, elf.len() as u64);
        delta.push(16);
        let word = ((SEG as u64 + 6) << 2) | 2;
        for k in 0..SEGS {
            write_varint(&mut delta, 0);
            write_varint(&mut delta, word);
            write_varint(&mut delta, 1);
            write_varint(&mut delta, 2);
            delta.extend_from_slice(&[0x00, 0x05, 0x00, 0x0c, 0x00, 0x00]);
            delta.extend_from_slice(&elf[k * SEG..(k + 1) * SEG]);
        }

        let expected = crate::decode(&[] as &[u8], &delta).unwrap();
        assert_eq!(u64::from_le_bytes(expected[rela_off + 24..rela_off + 32].try_into().unwrap()), 0x120);

        // Even with 8 or 16 threads and segment 39 held until all other 39 segments finish,
        // `undo_in_order` must keep incremental undo and run at most 3 plan attempts (segments
        // 0, 39, 38).
        for (threads, hold) in [(1, None), (8, None), (16, None), (8, Some((SEGS - 1, SEGS - 1)))] {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(hold);
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            let written = decode_stream_mut(&mut empty_base, &delta[..], &mut out, DecodeOptions::default().threads(threads)).unwrap();
            assert_eq!(written, expected.len() as u64);
            assert_eq!(out, expected);
            let (calls, incremental) = TEST_UNDO_STATS.get();
            assert_eq!(incremental, Some(true), "threads={threads} hold={hold:?} must keep incremental undo");
            assert_eq!(calls, 3, "threads={threads} hold={hold:?} must plan only on segments 0, 39, 38");
            if hold.is_some() && crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "controlled worker hold must observe its threshold");
            }
        }
    }

    /// `undo_in_order` planning at the 32-segment boundary and `undo_hold` memory-limit checks
    /// must produce identical outcomes across thread counts and worker completion orders
    /// (council r22 Astra F2; council r23 Neon F1 / Astra F3 / Opus E1 / Astra B3).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn undo_in_order_memory_limit_independent_of_worker_order() {
        const SEG: usize = 65_536;
        const N_RELA: usize = 512;
        const N_DATA: usize = 512;
        const N_SHDR: usize = N_RELA + N_DATA + 1;
        // Incremental undo hold is 90,200 B (24,576 RELA + 65,624 span); each archive-entry
        // segment charges `room(65_536) = 65_600` B.
        // - 81,920 B: below hold -> incremental fails `TooLarge`, whole-output fallback succeeds.
        // - 131,072 B: in [90,200, 155,800) -> hold succeeds, part 2 inside hold fails `TooLarge`.
        // - 155,800 B: exact inclusive boundary (`90,200 + 65,600`) -> incremental succeeds.
        const BUDGET_BELOW_HOLD: usize = 81_920;
        const BUDGET_IN_WINDOW: usize = 131_072;
        const BUDGET_EXACT_FIT: usize = 155_800;

        let build = |name_segs: usize, corrupt_seg2: bool| {
            let segs = 3 + name_segs;
            let mut elf = vec![0u8; segs * SEG];
            elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
            elf[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
            elf[0x28..0x30].copy_from_slice(&64u64.to_le_bytes());
            elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
            elf[0x3c..0x3e].copy_from_slice(&u16::try_from(N_SHDR).unwrap().to_le_bytes());
            elf[0x3e..0x40].copy_from_slice(&u16::try_from(N_SHDR - 1).unwrap().to_le_bytes());

            let rela_base = 2 * SEG;
            for i in 0..N_RELA {
                let sh = 64 + i * 64;
                if i < name_segs {
                    elf[sh..sh + 4].copy_from_slice(&u32::try_from(i * SEG).unwrap().to_le_bytes());
                }
                elf[sh + 4..sh + 8].copy_from_slice(&4u32.to_le_bytes());
                elf[sh + 0x18..sh + 0x20].copy_from_slice(&((rela_base + i * 24) as u64).to_le_bytes());
                elf[sh + 0x20..sh + 0x28].copy_from_slice(&24u64.to_le_bytes());
                elf[sh + 0x38..sh + 0x40].copy_from_slice(&24u64.to_le_bytes());
            }
            let data_base = rela_base + N_RELA * 24;
            for i in 0..N_DATA {
                let sh = 64 + (N_RELA + i) * 64;
                elf[sh + 4..sh + 8].copy_from_slice(&1u32.to_le_bytes());
                elf[sh + 8..sh + 16].copy_from_slice(&1u64.to_le_bytes());
                elf[sh + 0x10..sh + 0x18].copy_from_slice(&((0x10000 + i * 8) as u64).to_le_bytes());
                elf[sh + 0x18..sh + 0x20].copy_from_slice(&((data_base + i * 8) as u64).to_le_bytes());
                elf[sh + 0x20..sh + 0x28].copy_from_slice(&8u64.to_le_bytes());
            }
            let sh_str = 64 + (N_SHDR - 1) * 64;
            elf[sh_str + 4..sh_str + 8].copy_from_slice(&3u32.to_le_bytes());
            elf[sh_str + 0x18..sh_str + 0x20].copy_from_slice(&((3 * SEG) as u64).to_le_bytes());
            elf[sh_str + 0x20..sh_str + 0x28].copy_from_slice(&((name_segs * SEG) as u64).to_le_bytes());
            elf[rela_base..rela_base + 8].copy_from_slice(&0x10000u64.to_le_bytes());
            elf[rela_base + 8..rela_base + 16].copy_from_slice(&8u64.to_le_bytes());
            elf[rela_base + 16..rela_base + 24].copy_from_slice(&0x1234u64.to_le_bytes());
            elf[data_base..data_base + 8].copy_from_slice(&0x55u64.to_le_bytes());

            let choice_byte = u8::try_from(filter::ELF_TABLES | (filter::ADDENDS << 1)).unwrap();
            let mut delta = vec![filter::FILTER_BYTE, choice_byte];
            segmented_header(&mut delta, 0, elf.len() as u64);
            delta.push(16);
            let word = ((SEG as u64 + 6) << 2) | 2;
            for k in 0..segs {
                write_varint(&mut delta, 0);
                write_varint(&mut delta, word);
                write_varint(&mut delta, 1);
                write_varint(&mut delta, 2);
                if corrupt_seg2 && k == 2 {
                    delta.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
                } else {
                    delta.extend_from_slice(&[0x00, 0x05, 0x00, 0x0c, 0x00, 0x00]);
                }
                delta.extend_from_slice(&elf[k * SEG..(k + 1) * SEG]);
            }
            (delta, data_base)
        };

        let (delta32, data_base32) = build(30, false);
        let expected32 = crate::decode(&[] as &[u8], &delta32).unwrap();
        assert_eq!(u64::from_le_bytes(expected32[data_base32..data_base32 + 8].try_into().unwrap()), 0x1289);

        // Verify controlled worker-order hold actually fires under unlimited parallel planning.
        {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(Some((3, 32)));
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            decode_stream_mut(&mut empty_base, &delta32[..], &mut out, DecodeOptions::default().threads(8)).unwrap();
            assert_eq!(out, expected32);
            assert_eq!(TEST_UNDO_STATS.get(), (32, Some(true)));
            if crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "segment 3 hold must reach 32 ready segments");
            }
        }

        // Case A: 30 name segments -> 32 needed header segments (0, 1, 3..=32).
        // Under both 81,920 B (below hold) and 131,072 B (in [90,200, 155,800)), all thread counts
        // must fail identically with `TooLarge`; at 155,800 B, all thread counts must succeed.
        for budget in [BUDGET_BELOW_HOLD, BUDGET_IN_WINDOW] {
            for threads in [1usize, 2, 8] {
                let mut out = Vec::new();
                let mut empty_base = Vec::new();
                let err = decode_stream_mut(
                    &mut empty_base,
                    &delta32[..],
                    &mut out,
                    DecodeOptions::default().threads(threads).max_memory(Some(budget)),
                )
                .expect_err("must fail with TooLarge across all thread counts");
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::TooLarge));
                assert_eq!(TEST_UNDO_STATS.get(), (32, Some(true)), "budget={budget} threads={threads}");
            }
        }
        for threads in [1usize, 2, 8] {
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            let written = decode_stream_mut(
                &mut empty_base,
                &delta32[..],
                &mut out,
                DecodeOptions::default().threads(threads).max_memory(Some(BUDGET_EXACT_FIT)),
            )
            .expect("exact inclusive boundary 155,800 B must succeed on all thread counts");
            assert_eq!(written, expected32.len() as u64);
            assert_eq!(out, expected32);
            assert_eq!(TEST_UNDO_STATS.get(), (32, Some(true)), "threads={threads}");
        }

        // Corrupt segment 2 at BUDGET_BELOW_HOLD: `undo_hold` fails before segment 2 is decoded on
        // every thread count, so error kind is `TooLarge` (not `Corrupt`) on 1, 2, and 8 threads.
        let (delta32_corrupt, _) = build(30, true);
        for threads in [1usize, 2, 8] {
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            let err = decode_stream_mut(
                &mut empty_base,
                &delta32_corrupt[..],
                &mut out,
                DecodeOptions::default().threads(threads).max_memory(Some(BUDGET_BELOW_HOLD)),
            )
            .expect_err("hold rejection must precede decoding segment 2");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(&Error::TooLarge),
                "threads={threads} must report TooLarge like 1 thread"
            );
        }

        // Case B: 31 name segments -> 33 needed header segments (0, 1, 3..=33). Must hit the
        // 32-segment cap, fall back to whole-output undo, and succeed identically on 1, 2, and 8
        // threads.
        let (delta33, data_base) = build(31, false);
        let expected = crate::decode(&[] as &[u8], &delta33).unwrap();
        assert_eq!(u64::from_le_bytes(expected[data_base..data_base + 8].try_into().unwrap()), 0x1289);
        {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(Some((1, 33)));
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            decode_stream_mut(&mut empty_base, &delta33[..], &mut out, DecodeOptions::default().threads(8)).unwrap();
            assert_eq!(out, expected);
            assert_eq!(TEST_UNDO_STATS.get(), (32, Some(false)));
            if crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "segment 1 hold must reach 33 ready segments");
            }
        }
        for threads in [1usize, 2, 8] {
            let mut out = Vec::new();
            let mut empty_base = Vec::new();
            let written = decode_stream_mut(
                &mut empty_base,
                &delta33[..],
                &mut out,
                DecodeOptions::default().threads(threads).max_memory(Some(BUDGET_BELOW_HOLD)),
            )
            .expect("33 needed header segments must fall back to whole-output undo and succeed");
            assert_eq!(written, expected.len() as u64);
            assert_eq!(out, expected);
            assert_eq!(TEST_UNDO_STATS.get(), (32, Some(false)), "threads={threads}");
        }
    }

    /// Ordinary multi-segment `PE_TABLES` deltas with `LAYOUT_SEPARATED` segments must also
    /// honour `DecodeOptions::max_memory` single-thread equivalence across 1, 2, and 8 threads
    /// at the exact inclusive literal-count boundary (council r23 Neon F1; r24 Astra B2 / Opus N3).
    #[test]
    fn undo_in_order_pe_separated_memory_limit_matches_one_thread() {
        const SEG: usize = 65_536;
        const PDATA_LEN: u32 = 40_008; // 3,334 * 12 bytes -> undo_hold = 40_008 + 64 + 65_536 = 105_608
        const UNDO_HOLD: usize = PDATA_LEN as usize + 64 + SEG;

        let build_pe = |segs: usize, sep_seg: usize| {
            let mut pe = vec![0u8; segs * SEG];
            pe[0..2].copy_from_slice(b"MZ");
            pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            let p = 0x80usize;
            pe[p..p + 4].copy_from_slice(b"PE\0\0");
            pe[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
            pe[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
            pe[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes()); // standard PE32+ optional header
            let opt = p + 24;
            pe[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
            pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
            // Data directory 3 (.pdata): RVA = 0x20000, size = PDATA_LEN.
            pe[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
            pe[opt + 140..opt + 144].copy_from_slice(&PDATA_LEN.to_le_bytes());
            // Section 0: virtual 0x20000, size PDATA_LEN, raw = 2 * SEG.
            let sh = opt + 240;
            pe[sh + 8..sh + 12].copy_from_slice(&PDATA_LEN.to_le_bytes());
            pe[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
            pe[sh + 16..sh + 20].copy_from_slice(&PDATA_LEN.to_le_bytes());
            pe[sh + 20..sh + 24].copy_from_slice(&u32::try_from(2 * SEG).unwrap().to_le_bytes());
            // Non-trivial .pdata entries so undo rewrites bytes.
            pe[2 * SEG..2 * SEG + 4].copy_from_slice(&1u32.to_le_bytes());
            pe[2 * SEG + 12..2 * SEG + 16].copy_from_slice(&2u32.to_le_bytes());

            // Fill the separated segment with i.i.d. 5-bit bytes so level 4 emits
            // `LAYOUT_SEPARATED` (`LiteralMode::Raw`) charging `lim.take(lit_count)`.
            let sep_bytes: Vec<u8> = noise(SEG, 77).into_iter().map(|b| b & 31).collect();
            pe[sep_seg * SEG..(sep_seg + 1) * SEG].copy_from_slice(&sep_bytes);

            let mut delta = vec![filter::FILTER_BYTE, u8::try_from(filter::PE_TABLES).unwrap()];
            segmented_header(&mut delta, 0, pe.len() as u64);
            delta.push(16); // 64 KiB
            let mut sep_lits = 0usize;
            for k in 0..segs {
                let seg = &pe[k * SEG..(k + 1) * SEG];
                let level = if k == sep_seg { 4 } else { 1 };
                let encoded = crate::encode_with(&[] as &[u8], seg, Options::level(level));
                assert_eq!(encoded[0] & 3, 0b10);
                let (head, used) = crate::read_varint(&encoded).unwrap();
                let (layout, _) = crate::parse_header(head);
                let body = &encoded[used..];
                if k == sep_seg {
                    assert_eq!(layout, crate::LAYOUT_SEPARATED);
                    let (lhead, _) = crate::read_varint(body).unwrap();
                    let lit_count = usize::try_from(lhead >> crate::codec::MODE_BITS).unwrap();
                    assert!(lit_count > 60_000 && lit_count <= SEG, "lit_count={lit_count}");
                    sep_lits = lit_count;
                } else {
                    assert_ne!(layout, crate::LAYOUT_SEPARATED);
                    assert_ne!(layout, crate::LAYOUT_SEGMENTED);
                }
                write_varint(&mut delta, 0);
                write_varint(&mut delta, ((body.len() as u64) << 2) | layout);
                delta.extend_from_slice(body);
            }
            (delta, sep_lits)
        };

        // Reproducer A (3 segments, seg 1 separated) and Reproducer B (5 segments, seg 4 separated):
        // derive the exact inclusive budget `UNDO_HOLD + sep_lits` from the observed literal count.
        for (segs, sep_seg) in [(3usize, 1usize), (5, 4)] {
            let (delta, sep_lits) = build_pe(segs, sep_seg);
            let exact_fit = UNDO_HOLD + sep_lits;
            let expected = crate::decode(&[] as &[u8], &delta).unwrap();
            assert_eq!(u32::from_le_bytes(expected[2 * SEG + 12..2 * SEG + 16].try_into().unwrap()), 3);

            // Both `150_000` and `exact_fit - 1` must fail with `TooLarge` on 1, 2, and 8 threads.
            for budget in [150_000, exact_fit - 1] {
                for threads in [1usize, 2, 8] {
                    let mut out = Vec::new();
                    let err = decode_stream_mut(
                        &mut [],
                        &delta[..],
                        &mut out,
                        DecodeOptions::default().threads(threads).max_memory(Some(budget)),
                    )
                    .expect_err("separated segment under undo_hold must fail with TooLarge");
                    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                    assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::TooLarge));
                }
            }

            // Exact inclusive fit `UNDO_HOLD + sep_lits` must succeed on 1, 2, and 8 threads.
            for threads in [1usize, 2, 8] {
                let mut out = Vec::new();
                let written = decode_stream_mut(
                    &mut [],
                    &delta[..],
                    &mut out,
                    DecodeOptions::default().threads(threads).max_memory(Some(exact_fit)),
                )
                .expect("exact inclusive boundary must succeed");
                assert_eq!(written, expected.len() as u64);
                assert_eq!(out, expected);
            }
        }
    }

    /// Post-planning worker decode faults must never preempt an earlier segment's `Undo::advance`
    /// error (`TooLarge` on unwind scratch) regardless of worker completion order, and the mutable
    /// base must be restored on error (council r24, Astra F1 / Opus E1).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn undo_in_order_error_order_matches_one_thread_after_planning() {
        const SEG: usize = 65_536;
        const PDATA_LEN: u32 = 40_008; // undo_hold = 105_608 B; PE_UNWIND scratch = 40_008 * 9 = 360_072 B

        let mut pe = vec![0u8; 3 * SEG];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        let p = 0x80usize;
        pe[p..p + 4].copy_from_slice(b"PE\0\0");
        pe[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
        pe[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        pe[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
        let opt = p + 24;
        pe[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        // Data directory 3 (.pdata): RVA = 0x20000, size = PDATA_LEN, lying in segment 1.
        pe[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
        pe[opt + 140..opt + 144].copy_from_slice(&PDATA_LEN.to_le_bytes());
        let sh = opt + 240;
        pe[sh + 8..sh + 12].copy_from_slice(&PDATA_LEN.to_le_bytes());
        pe[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
        pe[sh + 16..sh + 20].copy_from_slice(&PDATA_LEN.to_le_bytes());
        pe[sh + 20..sh + 24].copy_from_slice(&u32::try_from(SEG).unwrap().to_le_bytes());
        // Non-trivial .pdata entries so filtering modifies the base in place and must restore it.
        pe[SEG..SEG + 4].copy_from_slice(&1u32.to_le_bytes());
        pe[SEG + 12..SEG + 16].copy_from_slice(&2u32.to_le_bytes());

        // Non-empty base with a small 24-byte .pdata (2 entries) so `decode_stream_mut` filters
        // the base in place within `max_memory = 150_000` (792 B forward scratch, dropped before
        // planning) and must restore it on error, while the target output's 40,008-byte .pdata
        // requires 360,072 B inverse scratch.
        let mut original_base = pe.clone();
        original_base[opt + 140..opt + 144].copy_from_slice(&24u32.to_le_bytes());
        original_base[sh + 8..sh + 12].copy_from_slice(&24u32.to_le_bytes());
        original_base[sh + 16..sh + 20].copy_from_slice(&24u32.to_le_bytes());
        let mut check_base = original_base.clone();
        filter::Choice { filter: filter::PE_UNWIND, go: [0; 2] }.apply(&mut check_base, 0, true);
        assert_ne!(check_base, original_base, "base must be modified by PE_UNWIND forward filter");

        let mut filtered_target = pe.clone();
        filter::Choice { filter: filter::PE_UNWIND, go: [0; 2] }.apply(&mut filtered_target, 1, true);

        // Build a 3-segment PE_UNWIND delta: segments 0 and 1 are valid, segment 2 is corrupt.
        let mut delta = vec![filter::FILTER_BYTE, u8::try_from(filter::PE_UNWIND).unwrap()];
        segmented_header(&mut delta, original_base.len() as u64, pe.len() as u64);
        delta.push(16);
        for k in 0..3usize {
            if k == 2 {
                // LiteralMode::Inline (7) with invalid model bits (4) -> worker fails with Error::Corrupt.
                let bad = [0x27u8];
                write_varint(&mut delta, 0);
                write_varint(&mut delta, ((bad.len() as u64) << 2) | crate::LAYOUT_SEPARATED);
                delta.extend_from_slice(&bad);
            } else {
                let seg = &filtered_target[k * SEG..(k + 1) * SEG];
                let encoded = crate::encode_with(&[] as &[u8], seg, Options::level(1));
                assert_eq!(encoded[0] & 3, 0b10);
                let (head, used) = crate::read_varint(&encoded).unwrap();
                let (layout, _) = crate::parse_header(head);
                let body = &encoded[used..];
                write_varint(&mut delta, 0);
                write_varint(&mut delta, ((body.len() as u64) << 2) | layout);
                delta.extend_from_slice(body);
            }
        }

        // Case 1: max_memory = 150_000 sits between undo_hold (105_608) and hold + scratch (465_680).
        // Segment 1's `Undo::advance` must fail with `TooLarge` before segment 2's `Corrupt`
        // across all thread counts and both forced completion orders.
        for (threads, hold) in [
            (1usize, None),
            (2, None),
            (8, None),
            (2, Some((1usize, 1usize))), // hold seg 1 until seg 2's Corrupt arrives first
            (8, Some((1, 1))),
            (2, Some((2, 1))), // hold seg 2 until seg 1 arrives first
        ] {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(hold);
            let mut base = original_base.clone();
            let mut out = Vec::new();
            let err = decode_stream_mut(
                &mut base,
                &delta[..],
                &mut out,
                DecodeOptions::default().threads(threads).max_memory(Some(150_000)),
            )
            .expect_err("segment 1 undo scratch exceeds max_memory");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(&Error::TooLarge),
                "threads={threads} hold={hold:?} must report TooLarge like 1 thread"
            );
            assert_eq!(out.len(), SEG, "threads={threads} hold={hold:?} must write only segment 0 before failing on segment 1");
            assert_eq!(base, original_base, "mutable base must be restored on error");
            if hold.is_some() && crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "controlled hold {hold:?} must observe its threshold");
            }
        }

        // Case 2: max_memory = 500_000 fits hold + scratch (465_680), so segment 1's undo succeeds
        // and segment 2's `Corrupt` is reported consistently in both worker orders.
        for (threads, hold) in [(1usize, None), (2, Some((1usize, 1usize))), (8, Some((2, 1)))] {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(hold);
            let mut base = original_base.clone();
            let mut out = Vec::new();
            let err = decode_stream_mut(
                &mut base,
                &delta[..],
                &mut out,
                DecodeOptions::default().threads(threads).max_memory(Some(500_000)),
            )
            .expect_err("segment 2 is corrupt");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(&Error::Corrupt),
                "threads={threads} hold={hold:?} must report Corrupt once segment 1 undo succeeds"
            );
            assert_eq!(out.len(), 2 * SEG, "threads={threads} hold={hold:?} must write segments 0 and 1 before failing on segment 2");
            assert_eq!(base, original_base, "mutable base must be restored on error");
            if hold.is_some() && crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "controlled hold {hold:?} must observe its threshold");
            }
        }
    }

    /// Without a memory limit, a Filter 13 (`PE_UNWIND`) structural refusal (`!layout.few()`) in
    /// `Undo::advance` must not preempt a later inner-segment decode error (`Corrupt`), matching
    /// whole-buffer `decode` across all thread counts and worker completion orders while keeping
    /// `TooLarge` when all inner segments decode and preserving writer errors (council r25,
    /// Astra F1).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn undo_in_order_unlimited_inner_error_precedes_pe_structural_refusal() {
        const SEG: usize = 65_536;
        struct FailWriter;
        impl Write for FailWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "sink closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        // Build a PE32+ image with `S = 14` sections (1 non-code holding 12-byte `.pdata`, 13
        // code sections) so `E = 1`, `L = 12`, and `S * E = 14 > 12 = L` (`!layout.few()`).
        let make_refused_pe = |n_segs: usize, pdata_off: usize| {
            let mut pe = vec![0u8; n_segs * SEG];
            pe[0..2].copy_from_slice(b"MZ");
            pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            let p = 0x80usize;
            pe[p..p + 4].copy_from_slice(b"PE\0\0");
            pe[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
            pe[p + 6..p + 8].copy_from_slice(&14u16.to_le_bytes()); // S = 14 sections
            pe[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
            let opt = p + 24;
            pe[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
            pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
            // Data directory 3 (.pdata): RVA = 0x20000, size = 12 -> 1 whole entry (E = 1).
            pe[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
            pe[opt + 140..opt + 144].copy_from_slice(&12u32.to_le_bytes());
            let sh = opt + 240;
            // Section 0: non-code data section holding `.pdata` at `pdata_off..pdata_off + 12`.
            pe[sh + 8..sh + 12].copy_from_slice(&12u32.to_le_bytes());
            pe[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
            pe[sh + 16..sh + 20].copy_from_slice(&12u32.to_le_bytes());
            pe[sh + 20..sh + 24].copy_from_slice(&u32::try_from(pdata_off).unwrap().to_le_bytes());
            // Sections 1..14: code sections (`IMAGE_SCN_MEM_EXECUTE`) so they count in `S`
            // without lowering `span.0`.
            for i in 1..14usize {
                let s = sh + 40 * i;
                pe[s + 36..s + 40].copy_from_slice(&0x2000_0000u32.to_le_bytes());
            }
            pe
        };

        // Mutable base with 1 section and 24-byte `.pdata` (passes `holds` / `apart` and is
        // modified in place by forward Filter 13 so we verify restoration on every error).
        let make_base = |n_segs: usize| {
            let mut base = vec![0u8; n_segs * SEG];
            base[0..2].copy_from_slice(b"MZ");
            base[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            let p = 0x80usize;
            base[p..p + 4].copy_from_slice(b"PE\0\0");
            base[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes());
            base[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes());
            base[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
            let opt = p + 24;
            base[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
            base[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
            base[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
            base[opt + 140..opt + 144].copy_from_slice(&24u32.to_le_bytes());
            let sh = opt + 240;
            base[sh + 8..sh + 12].copy_from_slice(&24u32.to_le_bytes());
            base[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
            base[sh + 16..sh + 20].copy_from_slice(&24u32.to_le_bytes());
            base[sh + 20..sh + 24].copy_from_slice(&0x1000u32.to_le_bytes());
            base[0x1000..0x1004].copy_from_slice(&1u32.to_le_bytes());
            base[0x100c..0x1010].copy_from_slice(&2u32.to_le_bytes());
            let mut check = base.clone();
            filter::Choice { filter: filter::PE_UNWIND, go: [0; 2] }.apply(&mut check, 0, true);
            assert_ne!(check, base, "base must be modified by PE_UNWIND forward filter");
            base
        };

        let build_delta = |base_len: usize, target: &[u8], corrupt_seg: Option<usize>| {
            let n_segs = target.len() / SEG;
            let mut delta = vec![filter::FILTER_BYTE, u8::try_from(filter::PE_UNWIND).unwrap()];
            segmented_header(&mut delta, base_len as u64, target.len() as u64);
            delta.push(16);
            for k in 0..n_segs {
                if corrupt_seg == Some(k) {
                    let bad = [0x27u8];
                    write_varint(&mut delta, 0);
                    write_varint(&mut delta, ((bad.len() as u64) << 2) | crate::LAYOUT_SEPARATED);
                    delta.extend_from_slice(&bad);
                } else {
                    let seg = &target[k * SEG..(k + 1) * SEG];
                    let encoded = crate::encode_with(&[] as &[u8], seg, Options::level(1));
                    assert_eq!(encoded[0] & 3, 0b10);
                    let (head, used) = crate::read_varint(&encoded).unwrap();
                    let (layout, _) = crate::parse_header(head);
                    let body = &encoded[used..];
                    write_varint(&mut delta, 0);
                    write_varint(&mut delta, ((body.len() as u64) << 2) | layout);
                    delta.extend_from_slice(body);
                }
            }
            delta
        };

        // Part A: 2 segments, `.pdata` in segment 0 (`0x1000..0x100c`) -> crosses the planning
        // boundary when segment 1 arrives before segment 0 vs after segment 0.
        let base2 = make_base(2);
        let target2 = make_refused_pe(2, 0x1000);
        let delta2_corrupt = build_delta(base2.len(), &target2, Some(1));
        let delta2_control = build_delta(base2.len(), &target2, None);

        assert_eq!(crate::decode(&base2, &delta2_corrupt), Err(Error::Corrupt));
        assert_eq!(crate::decode(&base2, &delta2_control), Err(Error::TooLarge));

        for (label, delta, expected) in [
            ("corrupt_seg1", &delta2_corrupt, Error::Corrupt),
            ("valid_control", &delta2_control, Error::TooLarge),
        ] {
            for (threads, hold) in [
                (1usize, None),
                (2, None),
                (8, None),
                (2, Some((0usize, 1usize))), // seg 1 arrives before seg 0 (pre-plan)
                (2, Some((1, 1))),           // seg 0 arrives before seg 1 (triggers Undo::advance)
            ] {
                let _clear = ClearHold;
                TEST_HOLD_SEGMENT.set(hold);
                let mut base = base2.clone();
                let mut out = Vec::new();
                let err = decode_stream_mut(
                    &mut base,
                    &delta[..],
                    &mut out,
                    DecodeOptions::default().threads(threads),
                )
                .expect_err("must fail");
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert_eq!(
                    err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                    Some(&expected),
                    "{label} decode_stream_mut threads={threads} hold={hold:?} must match whole-buffer decode"
                );
                assert_eq!(out.len(), 0, "{label} must stop writing on segment 0 undo refusal");
                assert_eq!(base, base2, "{label} must restore mutable base on error");
                if hold.is_some() && crate::sync::THREADS {
                    assert!(TEST_HOLD_REACHED.get(), "{label} hold {hold:?} must observe its threshold");
                }
            }

            // Shared mapped route must agree as well.
            for (threads, hold) in [(1usize, None), (2, Some((1usize, 1usize)))] {
                let _clear = ClearHold;
                TEST_HOLD_SEGMENT.set(hold);
                let mut base = base2.clone();
                let mut out = Vec::new();
                let err = decode_mapped_mut(
                    &mut base,
                    delta,
                    &mut out,
                    DecodeOptions::default().threads(threads),
                )
                .expect_err("mapped route must fail");
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected));
                assert_eq!(out.len(), 0);
                assert_eq!(base, base2);
                if hold.is_some() && crate::sync::THREADS {
                    assert!(TEST_HOLD_REACHED.get());
                }
            }
        }

        // Part B: 3 segments, `.pdata` in segment 1 (`SEG..SEG + 12`), segment 2 corrupt ->
        // exercises both post-plan fault already recorded and post-plan fault not yet received,
        // plus writer error ordering on segment 0.
        let base3 = make_base(3);
        let target3 = make_refused_pe(3, SEG);
        let delta3_corrupt = build_delta(base3.len(), &target3, Some(2));
        assert_eq!(crate::decode(&base3, &delta3_corrupt), Err(Error::Corrupt));

        for (threads, hold) in [
            (1usize, None),
            (2, Some((1usize, 2usize))), // seg 0 + seg 2 arrive before seg 1 (`fault` already set)
            (2, Some((2, 2))),           // seg 0 + seg 1 arrive before seg 2 (`fault` is None)
        ] {
            let _clear = ClearHold;
            TEST_HOLD_SEGMENT.set(hold);
            let mut base = base3.clone();
            let mut out = Vec::new();
            let err = decode_stream_mut(
                &mut base,
                &delta3_corrupt[..],
                &mut out,
                DecodeOptions::default().threads(threads),
            )
            .expect_err("segment 2 is corrupt");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                Some(&Error::Corrupt),
                "post-plan 3-seg threads={threads} hold={hold:?} must report Corrupt"
            );
            assert_eq!(out.len(), SEG, "must write segment 0 and stop before segment 1");
            assert_eq!(base, base3);
            if hold.is_some() && crate::sync::THREADS {
                assert!(TEST_HOLD_REACHED.get(), "3-seg hold {hold:?} must observe its threshold");
            }
        }

        // Writer error on segment 0 must still be returned directly before segment 1's undo.
        let mut base = base3.clone();
        let err = decode_stream_mut(
            &mut base,
            &delta3_corrupt[..],
            FailWriter,
            DecodeOptions::default().threads(1),
        )
        .expect_err("writer fails on segment 0");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(base, base3);
    }

    /// Decode work and time estimators must saturate rather than overflowing `u64` on large
    /// declared lengths (including 64-bit `new_len` up to `2^59 - 1`, council r23 Astra F4;
    /// r24 Astra B3).
    #[test]
    fn decode_work_estimators_saturate_without_overflow() {
        let huge = usize::MAX;
        let past_inline_cap = usize::try_from(u64::MAX / 113 + 1).unwrap_or(usize::MAX);
        for len in [past_inline_cap, huge] {
            for (layout, rate) in [
                (crate::LAYOUT_INLINE, 113u64),
                (crate::LAYOUT_SEPARATED, 204u64),
                (crate::LAYOUT_FAST, 769u64),
            ] {
                let expected = (len as u64).saturating_mul(rate) / 1000;
                assert_eq!(crate::segment_work(layout, &[], len), expected);
                assert_eq!(crate::segment_time(layout, &[], len), expected);
            }
            let min_delta = (len as u64).saturating_mul(769) / 1000;
            assert!(crate::delta_work(&[], 0, len) >= min_delta);
        }
        // Signed `hash_work` saturates cleanly too.
        let sign = Signing::new(&[], 0).unwrap();
        assert_eq!(hash_work(Some(&sign), huge), (huge as u64).saturating_mul(2700) / 1000);

        // Directly exercise `read_ahead` accumulation with `asked_threads() == 0` so `cap > 1`
        // accumulates multiple saturating segments without overflowing `u64`.
        let mut emitted = 0usize;
        let (first, work, err) = DecodeOptions::default().run(|_| {
            read_ahead(
                &mut || {
                    if emitted < 4 {
                        emitted += 1;
                        Ok(Some((0, crate::LAYOUT_INLINE, Cow::Borrowed(&[]), huge, 0..0)))
                    } else {
                        Ok(None)
                    }
                },
                4,
                Some(&sign),
            )
        });
        assert!(err.is_none());
        if crate::sync::THREADS && crate::decode_thread_cap(4) > 1 {
            assert_eq!(first.len(), 4);
            let single = crate::segment_work(crate::LAYOUT_INLINE, &[], huge).saturating_add(hash_work(Some(&sign), huge));
            assert_eq!(work, single.saturating_mul(4));
        }

        // End-to-end 64-bit `decode_stream_mut` (filtered -> `undo_in_order`) and `decode_stream`
        // (unfiltered -> `decode_in_order` -> `read_ahead`) with declared `new_len > u64::MAX / 113`:
        // must return `Err(InvalidData)` cleanly on both auto-thread and 1-thread modes.
        #[cfg(target_pointer_width = "64")]
        {
            let huge_len = (u64::MAX / 113) + 65_536;
            let seg = 1usize << 16;
            let units = huge_len.div_ceil(seg as u64);

            // Filtered segmented delta (`undo_in_order`).
            let mut filtered = vec![filter::FILTER_BYTE, u8::try_from(filter::PE_TABLES).unwrap()];
            segmented_header(&mut filtered, 0, huge_len);
            filtered.push(16);
            write_varint(&mut filtered, 0);
            write_varint(&mut filtered, 2); // LAYOUT_SEGMENTED, 0-byte body
            write_varint(&mut filtered, units);
            write_varint(&mut filtered, 2);

            for threads in [0usize, 1] {
                let err = decode_stream_mut(
                    &mut [],
                    &filtered[..],
                    io::sink(),
                    DecodeOptions::default().threads(threads).max_memory(Some(1 << 20)),
                )
                .expect_err("huge declared length must fail cleanly without overflow");
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            }

            // Unfiltered multi-segment delta (`decode_in_order` -> `read_ahead`).
            let mut plain = Vec::new();
            segmented_header(&mut plain, 0, huge_len);
            plain.push(16);
            let half = units / 2;
            for u in [half, units - half] {
                write_varint(&mut plain, 0);
                write_varint(&mut plain, 2); // LAYOUT_SEGMENTED, 0-byte body
                write_varint(&mut plain, u);
                write_varint(&mut plain, 2);
            }
            for threads in [0usize, 1] {
                let err = decode_stream(
                    &[],
                    &plain[..],
                    io::sink(),
                    DecodeOptions::default().threads(threads).max_memory(Some(1 << 20)),
                )
                .expect_err("huge unfiltered declared length must fail cleanly without overflow");
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    /// Filter 8's streaming signature validation (`Signed` / `Signing::write`) must defer internal
    /// refusals (non-zero slot bytes, missing hash, carry mismatch) until the inner delta and any
    /// inner filter undo complete, while still propagating genuine caller sink I/O errors directly
    /// (council r26, Opus F1 / Astra F4).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn filter8_slot_refusal_defers_to_inner_faults() {
        const SEG: usize = 65_536;

        #[derive(Clone, Copy)]
        enum BadSeg {
            Unsupported,
            Truncated,
        }

        struct ClearHold;
        impl Drop for ClearHold {
            fn drop(&mut self) {
                TEST_HOLD_SEGMENT.set(None);
                TEST_HOLD_REACHED.set(false);
            }
        }

        struct FailWriter;
        impl Write for FailWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "sink failed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let wrap_filter8 = |start: u64, limit: u64, gap: u64, page_log: u64, inner: &[u8]| {
            let mut out = vec![filter::FILTER_BYTE, u8::try_from(filter::MACHO_SIGNATURE).unwrap(), 1];
            for v in [start, limit, gap, page_log] {
                write_varint(&mut out, v);
            }
            out.extend_from_slice(inner);
            out
        };

        let build_inner = |inner_filter: Option<u64>, base_len: usize, target: &[u8], bad: Option<(usize, BadSeg)>| {
            let n_segs = target.len() / SEG;
            let mut delta = Vec::new();
            if let Some(f) = inner_filter {
                delta.push(filter::FILTER_BYTE);
                write_varint(&mut delta, f);
            }
            segmented_header(&mut delta, base_len as u64, target.len() as u64);
            delta.push(16);
            for k in 0..n_segs {
                match bad {
                    Some((idx, BadSeg::Unsupported)) if idx == k => {
                        let body = [0u8, 0x10]; // archive entry, slice 0, retired first byte 0x10
                        write_varint(&mut delta, 0);
                        write_varint(&mut delta, ((body.len() as u64) << 2) | crate::LAYOUT_SEGMENTED);
                        write_varint(&mut delta, 1);
                        write_varint(&mut delta, 2);
                        delta.extend_from_slice(&body);
                    }
                    Some((idx, BadSeg::Truncated)) if idx == k => {
                        // Truncated separated segment body (claims 0 bytes for a 64 KiB segment).
                        write_varint(&mut delta, 0);
                        write_varint(&mut delta, crate::LAYOUT_SEPARATED);
                    }
                    _ => {
                        let seg = &target[k * SEG..(k + 1) * SEG];
                        let encoded = crate::encode_with(&[] as &[u8], seg, Options::level(1));
                        assert_eq!(encoded[0] & 3, 0b10);
                        let (head, used) = crate::read_varint(&encoded).unwrap();
                        let (layout, _) = crate::parse_header(head);
                        let body = &encoded[used..];
                        write_varint(&mut delta, 0);
                        write_varint(&mut delta, ((body.len() as u64) << 2) | layout);
                        delta.extend_from_slice(body);
                    }
                }
            }
            delta
        };

        // 3-segment target: segment 0 is clean plain data, segment 1 has non-zero slot bytes at
        // `SEG + 4096..SEG + 4128` for a Filter 8 table `(start = SEG, limit = 4096, gap = 0, page_log = 12)`.
        let mut target = vec![0u8; 3 * SEG];
        target[SEG + 4096..SEG + 4128].fill(0xAA);

        // Part A: Filter 8 directly around a segmented core delta (`decode_in_order`).
        let core_unsup = wrap_filter8(SEG as u64, 4096, 0, 12, &build_inner(None, 0, &target, Some((2, BadSeg::Unsupported))));
        let core_trunc = wrap_filter8(SEG as u64, 4096, 0, 12, &build_inner(None, 0, &target, Some((2, BadSeg::Truncated))));
        let core_ctrl = wrap_filter8(SEG as u64, 4096, 0, 12, &build_inner(None, 0, &target, None));

        for (label, delta, expected) in [
            ("core_unsup", &core_unsup, Error::UnsupportedVersion),
            ("core_trunc", &core_trunc, Error::Truncated),
            ("core_ctrl", &core_ctrl, Error::Corrupt),
        ] {
            assert_eq!(crate::decode(b"", delta), Err(expected), "{label} whole-buffer decode");
            for threads in [1usize, 2, 8] {
                let mut out_s = Vec::new();
                let err_s = decode_stream_mut(&mut [], &delta[..], &mut out_s, DecodeOptions::default().threads(threads))
                    .expect_err("must fail");
                assert_eq!(err_s.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected), "{label} stream t={threads}");
                assert_eq!(out_s.len(), SEG, "{label} stream must stop forwarding once segment 1's slot refuses");

                let mut out_m = Vec::new();
                let err_m = decode_mapped_mut(&mut [], delta, &mut out_m, DecodeOptions::default().threads(threads))
                    .expect_err("must fail");
                assert_eq!(err_m.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected), "{label} mapped t={threads}");
                assert_eq!(out_m.len(), SEG, "{label} mapped must stop forwarding once segment 1's slot refuses");
            }
        }
        // Genuine sink I/O error on segment 0 propagates directly.
        let sink_err = decode_stream_mut(&mut [], &core_unsup[..], FailWriter, DecodeOptions::default().threads(1))
            .expect_err("sink error must propagate");
        assert_eq!(sink_err.kind(), io::ErrorKind::BrokenPipe);

        // Part B: Filter 8 around Filter 7 (`undo_in_order`) across all thread counts and forced worker orders.
        let filt_unsup = wrap_filter8(
            SEG as u64,
            4096,
            0,
            12,
            &build_inner(Some(filter::PE_TABLES), 0, &target, Some((2, BadSeg::Unsupported))),
        );
        let filt_ctrl = wrap_filter8(
            SEG as u64,
            4096,
            0,
            12,
            &build_inner(Some(filter::PE_TABLES), 0, &target, None),
        );

        for (label, delta, expected) in [
            ("filt7_unsup", &filt_unsup, Error::UnsupportedVersion),
            ("filt7_ctrl", &filt_ctrl, Error::Corrupt),
        ] {
            assert_eq!(crate::decode(b"", delta), Err(expected), "{label} whole-buffer decode");
            for (threads, hold) in [
                (1usize, None),
                (2, None),
                (8, None),
                (2, Some((0usize, 1usize))),
                (2, Some((1, 2))),
                (2, Some((2, 2))),
            ] {
                let _clear = ClearHold;
                TEST_HOLD_SEGMENT.set(hold);
                let mut out = Vec::new();
                let err = decode_stream_mut(&mut [], &delta[..], &mut out, DecodeOptions::default().threads(threads))
                    .expect_err("must fail");
                assert_eq!(
                    err.get_ref().and_then(|e| e.downcast_ref::<Error>()),
                    Some(&expected),
                    "{label} stream t={threads} hold={hold:?}"
                );
                assert!(out.len() <= SEG, "{label} must stop forwarding after segment 1's slot refusal");
                if hold.is_some() && crate::sync::THREADS {
                    assert!(TEST_HOLD_REACHED.get(), "{label} hold {hold:?} must be reached");
                }
            }
            for (threads, hold) in [(1usize, None), (2, Some((2usize, 2usize)))] {
                let _clear = ClearHold;
                TEST_HOLD_SEGMENT.set(hold);
                let mut out = Vec::new();
                let err = decode_mapped_mut(&mut [], delta, &mut out, DecodeOptions::default().threads(threads))
                    .expect_err("must fail");
                assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected));
                assert!(out.len() <= SEG);
                if hold.is_some() && crate::sync::THREADS {
                    assert!(TEST_HOLD_REACHED.get());
                }
            }
        }
        let sink_err = decode_stream_mut(&mut [], &filt_unsup[..], FailWriter, DecodeOptions::default().threads(1))
            .expect_err("sink error must propagate");
        assert_eq!(sink_err.kind(), io::ErrorKind::BrokenPipe);

        // Part C: Filter 8 around Filter 13 where segment 0 has a non-zero slot (`4096..4128`) and
        // segment 1 triggers Filter 13's `S * E > L` (`TooLarge`) undo refusal -> `TooLarge` wins.
        let mut pe_refused = vec![0u8; 2 * SEG];
        pe_refused[0..2].copy_from_slice(b"MZ");
        let p = 0x80usize;
        pe_refused[0x3c..0x40].copy_from_slice(&u32::try_from(p).unwrap().to_le_bytes());
        pe_refused[p..p + 4].copy_from_slice(b"PE\0\0");
        pe_refused[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        pe_refused[p + 6..p + 8].copy_from_slice(&14u16.to_le_bytes());
        pe_refused[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
        let opt = p + 24;
        pe_refused[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        pe_refused[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        pe_refused[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
        pe_refused[opt + 140..opt + 144].copy_from_slice(&12u32.to_le_bytes());
        let sh = opt + 240;
        pe_refused[sh + 8..sh + 12].copy_from_slice(&12u32.to_le_bytes());
        pe_refused[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
        pe_refused[sh + 16..sh + 20].copy_from_slice(&12u32.to_le_bytes());
        pe_refused[sh + 20..sh + 24].copy_from_slice(&u32::try_from(SEG).unwrap().to_le_bytes());
        for i in 1..14usize {
            let s = sh + i * 40;
            pe_refused[s + 36..s + 40].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        }
        pe_refused[4096..4128].fill(0xBB); // non-zero slot in segment 0!
        let filt13_too_large = wrap_filter8(
            0,
            4096,
            0,
            12,
            &build_inner(Some(filter::PE_UNWIND), 0, &pe_refused, None),
        );
        assert_eq!(crate::decode(b"", &filt13_too_large), Err(Error::TooLarge));
        for threads in [1usize, 2, 8] {
            let mut out = Vec::new();
            let err = decode_stream_mut(&mut [], &filt13_too_large[..], &mut out, DecodeOptions::default().threads(threads))
                .expect_err("must fail with TooLarge");
            assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::TooLarge));
            assert_eq!(out.len(), 0);
        }
    }

    /// Writer-originated `io::ErrorKind::UnexpectedEof` must propagate verbatim (kind and payload)
    /// across `decode_stream`, `decode_stream_mut`, and `decode_mapped_mut` (including valid
    /// signed segmented deltas with zero slots), while short delta inputs still map to
    /// `Error::Truncated` (council r27, Astra F4). Also verifies `Signing` clears its hash cache
    /// and ignores further `hash_inside` calls on refusal, Filter 8 + Filter 7 enforces bounded
    /// hash memory deterministically across thread counts (Astra F2), and a non-empty PE base
    /// rewritten in place by Filter 7 is restored bit-for-bit after a deferred Filter 8 refusal
    /// (Opus B4 / Astra B3).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn writer_unexpected_eof_and_signing_refusal_cache_and_base_restore() {
        const SEG: usize = 1 << 16;
        struct EofSink;
        impl Write for EofSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if buf.is_empty() {
                    Ok(0)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "sink failed"))
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let assert_sink_eof = |res: io::Result<u64>, label: &str| {
            let err = res.expect_err(label);
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{label}: {err:?}");
            assert_eq!(format!("{err}"), "sink failed", "{label}: {err:?}");
            assert!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()).is_none(), "{label}");
        };
        let assert_truncated = |res: io::Result<u64>, label: &str| {
            let err = res.expect_err(label);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err:?}");
            assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::Truncated), "{label}");
        };

        let opts = DecodeOptions::default();

        // Build a valid 2-segment Filter 8 delta with zero slots (table: 1 page [0..4096), slot
        // [4096..4128) all zero).
        let zeros = vec![0u8; 2 * SEG];
        let seg_body = {
            let enc = crate::encode_one(b"", &zeros[..SEG], Options::level(1).check(false).containers(false));
            let (head, used) = crate::read_varint(&enc).unwrap();
            (((head >> 2) & 3), enc[used..].to_vec())
        };
        let mut seg_core = Vec::new();
        let diff = i64::try_from(zeros.len()).unwrap();
        write_varint(&mut seg_core, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
        seg_core.push(16);
        for _ in 0..2 {
            write_varint(&mut seg_core, 0);
            write_varint(&mut seg_core, ((seg_body.1.len() as u64) << 2) | seg_body.0);
            seg_core.extend_from_slice(&seg_body.1);
        }
        let mut signed_delta = vec![0x20u8, 8];
        for v in [1u64, 0, 4096, 0, 12] {
            write_varint(&mut signed_delta, v);
        }
        signed_delta.extend_from_slice(&seg_core);
        let signed_checked = check::wrap(
            signed_delta.clone(),
            &crate::decode(b"", &signed_delta).unwrap(),
            Options::default().check(true),
        );
        assert_eq!(signed_checked[0], CHECK_BYTE);

        for (label, delta) in [
            ("seg_core", &seg_core[..]),
            ("signed_seg", &signed_delta[..]),
            ("signed_checked", &signed_checked[..]),
        ] {
            assert_sink_eof(decode_stream(b"", delta, EofSink, opts), &format!("decode_stream {label}"));
            assert_sink_eof(decode_stream_mut(&mut [], delta, EofSink, opts), &format!("decode_stream_mut {label}"));
            assert_sink_eof(decode_mapped_mut(&mut [], delta, EofSink, opts), &format!("decode_mapped_mut {label}"));
        }

        // Short-read controls must still map to `Error::Truncated`.
        for (label, short) in [
            ("empty", &[][..]),
            ("cut_varint", &[0x82u8][..]),
            ("cut_checked", &[CHECK_BYTE, 1, 2][..]),
            ("cut_seg_body", &seg_core[..seg_core.len() - 1]),
            ("cut_signed", &signed_delta[..signed_delta.len() - 1]),
        ] {
            assert_truncated(decode_stream(b"", short, io::sink(), opts), &format!("decode_stream {label}"));
            assert_truncated(decode_stream_mut(&mut [], short, io::sink(), opts), &format!("decode_stream_mut {label}"));
            assert_truncated(decode_mapped_mut(&mut [], short, io::sink(), opts), &format!("decode_mapped_mut {label}"));
        }

        // Part B: Direct `Signing` refusal clears cached hashes and ignores future `hash_inside`.
        let mut raw_tables = Vec::new();
        for v in [2u64, 0, 4096, 0, 12, 8192, 8192, 0, 12] {
            write_varint(&mut raw_tables, v);
        }
        let (tables, rest) = crate::codesign::read(&raw_tables).unwrap();
        assert_eq!(rest, []);
        let signing = Signing::new(&tables, 20000).unwrap();
        let page = vec![0u8; 4096];
        signing.hash_inside(0, &page, false);
        signing.hash_inside(8192, &vec![0u8; 8192], false);
        assert_eq!(signing.cached_hashes(), 3);
        let mut carry = Vec::new();
        let bad_slot = vec![0x55u8; 32];
        assert!(!signing.write(4096, &bad_slot, &mut carry, &mut |_| Ok(())).unwrap());
        assert_eq!(signing.cached_hashes(), 0, "refusal must clear cached hashes immediately");
        signing.hash_inside(8192, &vec![0u8; 8192], false);
        assert_eq!(signing.cached_hashes(), 0, "hash_inside must not repopulate after refusal");

        // Part C: Non-empty PE32+ base actually rewritten in place by Filter 7 under Filter 8 is
        // restored bit-for-bit after a deferred Filter 8 refusal (both on `Corrupt` and when a
        // later inner segment triggers `UnsupportedVersion`).
        let mut pe_base = vec![0u8; 0x400];
        pe_base[0..2].copy_from_slice(b"MZ");
        pe_base[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe_base[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe_base[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        pe_base[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        pe_base[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        pe_base[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        pe_base[0x98 + 108..0x98 + 112].copy_from_slice(&16u32.to_le_bytes());
        pe_base[0x98 + 136..0x98 + 140].copy_from_slice(&0x1000u32.to_le_bytes());
        pe_base[0x98 + 140..0x98 + 144].copy_from_slice(&24u32.to_le_bytes());
        let sh = 0x98 + 240;
        pe_base[sh + 8..sh + 12].copy_from_slice(&0x200u32.to_le_bytes());
        pe_base[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        pe_base[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes());
        pe_base[sh + 20..sh + 24].copy_from_slice(&0x200u32.to_le_bytes());
        // Two non-zero .pdata entries so Filter 7 genuinely mutates `pe_base` in place.
        pe_base[0x200..0x204].copy_from_slice(&0x1000u32.to_le_bytes());
        pe_base[0x204..0x208].copy_from_slice(&0x1040u32.to_le_bytes());
        pe_base[0x208..0x20c].copy_from_slice(&0x2000u32.to_le_bytes());
        pe_base[0x20c..0x210].copy_from_slice(&0x1100u32.to_le_bytes());
        pe_base[0x210..0x214].copy_from_slice(&0x1180u32.to_le_bytes());
        pe_base[0x214..0x218].copy_from_slice(&0x2020u32.to_le_bytes());
        let mut pe_check = pe_base.clone();
        filter::Choice { filter: filter::PE_TABLES, go: [0; 2] }.apply_held(&mut pe_check, 0, true);
        assert_ne!(pe_check, pe_base, "Filter 7 must actually rewrite pe_base in place");

        let mut bad_seg0 = vec![0u8; SEG];
        bad_seg0[4096..4128].fill(0xAA);
        let encode_seg_body = |seg: &[u8]| {
            let enc = crate::encode_one(&pe_check, seg, Options::level(1).check(false).containers(false));
            let (head, used) = crate::read_varint(&enc).unwrap();
            (((head >> 2) & 3), enc[used..].to_vec())
        };
        let b0 = encode_seg_body(&bad_seg0);
        let b1 = encode_seg_body(&zeros[..SEG]);
        let build_f8_f7 = |bad_seg1: bool| {
            let mut inner = vec![0x20u8, 7];
            let diff = i64::try_from(2 * SEG).unwrap() - i64::try_from(pe_base.len()).unwrap();
            write_varint(&mut inner, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
            inner.push(16);
            write_varint(&mut inner, 0);
            write_varint(&mut inner, ((b0.1.len() as u64) << 2) | b0.0);
            inner.extend_from_slice(&b0.1);
            if bad_seg1 {
                let bad = [0u8, 0x10];
                write_varint(&mut inner, 0);
                write_varint(&mut inner, ((bad.len() as u64) << 2) | 2);
                write_varint(&mut inner, 1);
                write_varint(&mut inner, 2);
                inner.extend_from_slice(&bad);
            } else {
                write_varint(&mut inner, 0);
                write_varint(&mut inner, ((b1.1.len() as u64) << 2) | b1.0);
                inner.extend_from_slice(&b1.1);
            }
            let mut d = vec![0x20u8, 8];
            for v in [1u64, 0, 4096, 0, 12] {
                write_varint(&mut d, v);
            }
            d.extend_from_slice(&inner);
            d
        };
        for (delta, expected) in [(build_f8_f7(true), Error::UnsupportedVersion), (build_f8_f7(false), Error::Corrupt)] {
            for threads in [1usize, 2, 8] {
                let mut b_s = pe_base.clone();
                let err_s = decode_stream_mut(&mut b_s, &delta[..], io::sink(), opts.threads(threads)).unwrap_err();
                assert_eq!(err_s.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected));
                assert_eq!(b_s, pe_base, "decode_stream_mut must restore mutated PE base");
                let mut b_m = pe_base.clone();
                let err_m = decode_mapped_mut(&mut b_m, &delta, io::sink(), opts.threads(threads)).unwrap_err();
                assert_eq!(err_m.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&expected));
                assert_eq!(b_m, pe_base, "decode_mapped_mut must restore mutated PE base");
            }
        }

        // Part D: Filter 8 around Filter 7 (`undo_in_order`) enforces hash memory bound
        // deterministically across thread counts.
        let mut f7_inner = vec![0x20u8, 7];
        let diff = i64::try_from(4 * SEG).unwrap();
        write_varint(&mut f7_inner, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
        f7_inner.push(16);
        for _ in 0..4 {
            write_varint(&mut f7_inner, 0);
            write_varint(&mut f7_inner, ((seg_body.1.len() as u64) << 2) | seg_body.0);
            f7_inner.extend_from_slice(&seg_body.1);
        }
        // Table covers 3 segments (48 pages -> hash_mem(48) = 6,656 B), slots in segment 3.
        let mut f8_f7_valid = vec![0x20u8, 8];
        for v in [1u64, 0, (3 * SEG) as u64, 0, 12] {
            write_varint(&mut f8_f7_valid, v);
        }
        f8_f7_valid.extend_from_slice(&f7_inner);
        let expected_out = crate::decode(b"", &f8_f7_valid).unwrap();
        for threads in [1usize, 2, 8] {
            let err = decode_stream_mut(
                &mut [],
                &f8_f7_valid[..],
                io::sink(),
                opts.threads(threads).max_memory(Some(4096)),
            )
            .unwrap_err();
            assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::TooLarge));
            let mut out = Vec::new();
            decode_stream_mut(
                &mut [],
                &f8_f7_valid[..],
                &mut out,
                opts.threads(threads).max_memory(Some(16 << 10)),
            )
            .unwrap();
            assert_eq!(out, expected_out);
        }
    }
}
