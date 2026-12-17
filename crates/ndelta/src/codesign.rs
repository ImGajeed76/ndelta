//! Code signatures: the page hashes of signed Mach-O images left to the decoder (filter 8).
//!
//! Every Mach-O image for ARM64 is signed (the linker signs it ad hoc), many for x86-64 too.
//! The signature's code directory holds the SHA-256 of each page of the image up to the
//! signature. An update moves code, so nearly every page changes and with it its hash: 32
//! bytes no delta can predict (Mach-O ARM64 tuning pairs at level 3: a median 8.7% of the
//! delta). The encoder zeroes the hashes it has verified in the new data and codes that; the
//! decoder computes them again from the data it rebuilt, which lies before them.

use crate::prelude::*;

use crate::Error;

/// A table of SHA-256 page hashes: slot `k`, the 32 bytes at `slots + 32 k`, is the hash of the
/// data from `start + k page` to the next page or to `start + limit`, all before the slots.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Table {
    start: usize,
    limit: usize,
    slots: usize,
    page_log: u32,
}

/// Page sizes from 4 KiB (x86-64, most ARM64 images) to 64 KiB (16 KiB: some ARM64 ones).
const PAGE_LOGS: core::ops::RangeInclusive<u32> = 12..=16;
/// At most this many tables in a delta (a universal image has one per slice).
const MAX_TABLES: usize = 64;
/// Pages hashed per job of the threads that verify or compute them (256 KiB of 4 KiB pages).
const CHUNK_PAGES: usize = 64;
/// SHA-256 in plain Rust, in thousandths of a nanosecond per byte of one core (about 12 cycles
/// a byte at the 4.5 a nanosecond [`crate::segment_work`] is fitted at; measured 10-15 over 40
/// pairs). The encoder does not know the decoder's processor, so it prices this rate although
/// `ndelta-sha256` uses the SHA instructions where there are some (about 1.6 cycles a byte).
pub(crate) const HASH_WORK: u64 = 2_700;
/// SHA-256 with the SHA-2 instructions of ARM64, which every ARM64 Mac has (the platform's, not a
/// file's property): about 3.4 cycles a byte, measured as the decoding time the filter adds to
/// Mach-O ARM64 tuning pairs at level 3 (gh 2.101.0: 31 ms for 39.7 MB; over 29 Mach-O pairs a
/// median 0.6 cycles a byte of the image, -2.7 to 8.2). Intel Macs often lack SHA-NI: x86-64
/// slices keep [`HASH_WORK`].
const HASH_SHA_WORK: u64 = 760;
/// The Mach-O CPU type of ARM64 images.
const CPU_ARM64: usize = 0x0100_000c;

impl Table {
    fn page(self) -> usize {
        1 << self.page_log
    }

    fn count(self) -> usize {
        self.limit.div_ceil(self.page())
    }

    /// Whether the table is as [`read`] accepts it, inside data of `len` bytes.
    fn fits(self, len: usize) -> bool {
        PAGE_LOGS.contains(&self.page_log)
            && self.limit > 0
            && self.start.checked_add(self.limit).is_some_and(|e| e <= self.slots)
            && self.count().checked_mul(32).and_then(|n| self.slots.checked_add(n)).is_some_and(|e| e <= len)
    }

    /// The data slot `k` hashes.
    fn hashed(self, data: &[u8], k: usize) -> &[u8] {
        let from = k * self.page();
        &data[self.start + from..self.start + self.limit.min(from + self.page())]
    }

    /// Where the slots are.
    fn slot_bytes(self) -> core::ops::Range<usize> {
        self.slots..self.slots + 32 * self.count()
    }

    /// The hashes of the pages, one after the other, on up to `threads` threads
    /// ([`CHUNK_PAGES`] a job).
    #[allow(clippy::disallowed_methods)] // the pages' hashes: 32 bytes a page of the data (4 KiB at least each), held
    fn hashes(self, data: &[u8], threads: usize) -> Vec<u8> {
        let page = |k| ndelta_sha256::sha256(self.hashed(data, k));
        crate::parallel(self.count().div_ceil(CHUNK_PAGES), threads, |c| {
            (c * CHUNK_PAGES..self.count().min((c + 1) * CHUNK_PAGES)).flat_map(page).collect::<Vec<u8>>()
        })
        .concat()
    }
}

fn be32(data: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)).ok()
}

/// One beyond the address space (32-bit targets) as the largest, as on 64-bit targets.
fn be64(data: &[u8], at: usize) -> Option<usize> {
    Some(usize::try_from(u64::from_be_bytes(*data.get(at..)?.first_chunk()?)).unwrap_or(usize::MAX))
}

fn le32(data: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_le_bytes(*data.get(at..)?.first_chunk()?)).ok()
}

/// The page hash tables of the code signatures of `data`, a thin Mach-O image or a universal
/// one (each slice signed on its own), that are SHA-256 with 32-byte slots, one per page up to
/// the code limit, after the pages they hash: as the code directories say, not yet verified.
pub(crate) fn tables(data: &[u8]) -> Vec<Table> {
    let mut tables = Vec::new();
    let fat = match data.get(..4) {
        Some([0xca, 0xfe, 0xba, 0xbe]) => Some(20),
        Some([0xca, 0xfe, 0xba, 0xbf]) => Some(32),
        _ => None,
    };
    match fat {
        // At most a few architectures (Java class files share the magic, with a version >= 45
        // where the count would be).
        Some(entry) if be32(data, 4).is_some_and(|n| n <= 16) => {
            for k in 0..be32(data, 4).unwrap_or(0) {
                let at = 8 + entry * k;
                let slice = if entry == 20 {
                    be32(data, at + 8).zip(be32(data, at + 12))
                } else {
                    be64(data, at + 8).zip(be64(data, at + 16))
                };
                if let Some((offset, size)) = slice {
                    macho(data, offset, offset.saturating_add(size).min(data.len()), &mut tables);
                }
            }
        }
        _ => {
            macho(data, 0, data.len(), &mut tables);
        }
    }
    tables.retain(|t| t.fits(data.len()));
    tables.truncate(MAX_TABLES);
    tables
}

/// [`tables`] of the thin Mach-O image at `data[start..end]`.
fn macho(data: &[u8], start: usize, end: usize, tables: &mut Vec<Table>) -> Option<()> {
    let image = data.get(start..end)?;
    let header = match image.get(..4)? {
        [0xcf, 0xfa, 0xed, 0xfe] => 32,
        [0xce, 0xfa, 0xed, 0xfe] => 28,
        _ => return None,
    };
    let mut at = header;
    let mut signature = None;
    for _ in 0..le32(image, 16)?.min(4096) {
        let cmd = le32(image, at)?;
        let len = le32(image, at + 4)?;
        // LC_CODE_SIGNATURE: the signature's offset and size.
        if cmd == 0x1d {
            signature = Some((le32(image, at + 8)?, le32(image, at + 12)?));
        }
        if len < 8 {
            break;
        }
        at = at.saturating_add(len);
    }
    let (offset, size) = signature?;
    let blob = image.get(offset..offset.checked_add(size)?)?;
    // The embedded signature: a super blob indexing the code directories among other blobs.
    if be32(blob, 0)? != 0xfade_0cc0 {
        return None;
    }
    for k in 0..be32(blob, 8)?.min(64) {
        let at = be32(blob, 16 + 8 * k)?;
        let Some(directory) = blob.get(at..) else { continue };
        if be32(directory, 0) != Some(0xfade_0c02) {
            continue;
        }
        let version = be32(directory, 8)?;
        let mut limit = be32(directory, 32)?;
        // Scattered pages (an old form) are not hashed in file order.
        if version >= 0x2_0100 && be32(directory, 44)? != 0 {
            continue;
        }
        if version >= 0x2_0300 && be64(directory, 56)? != 0 {
            limit = be64(directory, 56)?;
        }
        let slots = [offset, at, be32(directory, 16)?].into_iter().try_fold(start, usize::checked_add)?;
        let table = Table { start, limit, slots, page_log: u32::from(*directory.get(39)?) };
        // SHA-256 (hash type 2) in 32 bytes, a slot per page.
        if directory.get(36..38)? == [32, 2]
            && PAGE_LOGS.contains(&table.page_log)
            && be32(directory, 28)? == table.limit.div_ceil(table.page())
            && table.slots.saturating_add(32 * be32(directory, 28)?) <= end
        {
            #[allow(clippy::disallowed_methods)] // at most 16 architectures of 64 directories (`MAX_TABLES` kept)
            tables.push(table);
        }
    }
    Some(())
}

/// The tables of `tables` all of whose slots hold the hashes of their pages in `data`, apart
/// from each other ([`apart`]); hashed on up to `threads` threads.
pub(crate) fn verified(data: &[u8], tables: Vec<Table>, threads: usize) -> Vec<Table> {
    let mut tables: Vec<Table> = tables.into_iter().filter(|&t| t.hashes(data, threads) == data[t.slot_bytes()]).collect();
    // Of tables that overlap, the first.
    let mut kept: Vec<Table> = Vec::new();
    tables.retain(|&t| {
        let keep = apart(&kept.iter().copied().chain([t]).collect::<Vec<_>>());
        if keep {
            #[allow(clippy::disallowed_methods)] // at most `MAX_TABLES`
            kept.push(t);
        }
        keep
    });
    tables
}

/// Whether no table's hashed data or slots overlap another's or its own: then the decoder's
/// work is bounded by the output's size, and no slot depends on another.
fn apart(tables: &[Table]) -> bool {
    let ranges: Vec<(usize, usize)> = tables
        .iter()
        .flat_map(|t| [(t.start, t.start + t.limit), (t.slots, t.slots + 32 * t.count())])
        .collect();
    // At most 2 * MAX_TABLES ranges: each against those before it.
    ranges.iter().enumerate().all(|(i, a)| ranges[..i].iter().all(|b| a.1 <= b.0 || b.1 <= a.0))
}

/// The slot bytes of `tables` in `new` whose hashes are not among the base's (theirs as
/// [`tables`] reads them): about what the hashes would cost a delta.
pub(crate) fn new_slot_bytes(base: &[u8], new: &[u8], tables: &[Table]) -> usize {
    // A set inserted into one by one: a sort of these slices would be code of its own.
    let mut known = alloc::collections::BTreeSet::new();
    for t in self::tables(base) {
        for h in base[t.slot_bytes()].chunks(32) {
            #[allow(clippy::disallowed_methods)] // encoder: one a 32-byte slot of the base's tables (64 at most, apart)
            known.insert(h);
        }
    }
    tables
        .iter()
        .flat_map(|t| new[t.slot_bytes()].chunks(32))
        .filter(|h| !known.contains(h))
        .count()
        * 32
}

/// Zeroes the slots of `tables` in `data`; returns what they held.
pub(crate) fn zero(data: &mut [u8], tables: &[Table]) -> Vec<u8> {
    let mut kept = Vec::new();
    for t in tables {
        let slots = &mut data[t.slot_bytes()];
        #[allow(clippy::disallowed_methods)] // the slots of the tables kept, bytes of the data
        kept.extend_from_slice(slots);
        slots.fill(0);
    }
    kept
}

/// Puts back the slots [`zero`] took.
pub(crate) fn restore(data: &mut [u8], tables: &[Table], kept: &[u8]) {
    let mut at = 0;
    for t in tables {
        let n = 32 * t.count();
        data[t.slot_bytes()].copy_from_slice(&kept[at..at + n]);
        at += n;
    }
}

/// The nanoseconds an encoder prices the decoder's hashing for `tables` of `data` at: the bytes
/// of ARM64 images at [`HASH_SHA_WORK`], those of others at [`HASH_WORK`].
pub(crate) fn hash_work(data: &[u8], tables: &[Table]) -> u64 {
    let work = |t: &Table| {
        let rate = if le32(data, t.start + 4) == Some(CPU_ARM64) { HASH_SHA_WORK } else { HASH_WORK };
        rate * t.limit as u64
    };
    tables.iter().map(work).sum::<u64>() / 1000
}

/// Writes `tables` as [`read`] reads them: their count, then per table its start, its code
/// limit, the gap from the end of the hashed data to the slots, and the page size's log.
pub(crate) fn write(tables: &[Table], out: &mut Vec<u8>) {
    crate::write_varint(out, tables.len() as u64);
    for t in tables {
        for v in [t.start, t.limit, t.slots - t.start - t.limit, t.page_log as usize] {
            crate::write_varint(out, v as u64);
        }
    }
}

/// The tables of a delta of filter 8 and the inner delta after them.
pub(crate) fn read(delta: &[u8]) -> Result<(Vec<Table>, &[u8]), Error> {
    let mut used = 0;
    let mut raw = || -> Result<u64, Error> {
        let (v, n) = crate::read_varint(delta.get(used..).ok_or(Error::Truncated)?)?;
        used += n;
        Ok(v)
    };
    let count = usize::try_from(raw()?).map_err(|_| Error::Corrupt)?;
    // At least one table: encoders write the filter only where it leaves slots to fill.
    if count == 0 || count > MAX_TABLES {
        return Err(Error::Corrupt);
    }
    // Positions in the decoded data: past the address space (32-bit targets), too large here.
    let place = |v: u64| usize::try_from(v).map_err(|_| Error::TooLarge);
    #[allow(clippy::disallowed_methods)] // at most `MAX_TABLES` (checked above)
    let mut tables = Vec::with_capacity(count);
    // Each field checked as it is read: a limit of 0 or a page size's log outside 12..=16 is
    // corrupt before the fields after it are read.
    for _ in 0..count {
        let (start, limit) = (place(raw()?)?, place(raw()?)?);
        if limit == 0 {
            return Err(Error::Corrupt);
        }
        let gap = place(raw()?)?;
        let slots = start.checked_add(limit).and_then(|e| e.checked_add(gap)).ok_or(Error::TooLarge)?;
        let page_log = u32::try_from(raw()?).ok().filter(|l| PAGE_LOGS.contains(l)).ok_or(Error::Corrupt)?;
        #[allow(clippy::disallowed_methods)] // within its room: at most `MAX_TABLES` (checked above)
        tables.push(Table { start, limit, slots, page_log });
    }
    Ok((tables, &delta[used..]))
}

/// Refuses `tables` unless they lie in decoded data of `size` bytes, apart from each other.
pub(crate) fn check(tables: &[Table], size: usize) -> Result<(), Error> {
    if tables.iter().all(|t| t.fits(size)) && apart(tables) { Ok(()) } else { Err(Error::Corrupt) }
}

/// Writes the hashes of `tables` into their slots in `data`, the decoded data, on as many
/// threads as the work is worth (`one`: on this one, each hash straight into its slot, as with
/// a memory limit).
pub(crate) fn fill(data: &mut [u8], tables: &[Table], one: bool) -> Result<(), Error> {
    check(tables, data.len())?;
    // The encoder zeroed the slots it leaves to the decoder (FORMAT.md, filter 8).
    if tables.iter().any(|&t| data[t.slot_bytes()].iter().any(|&b| b != 0)) {
        return Err(Error::Corrupt);
    }
    // Apart, so in any order.
    for &t in tables {
        if one {
            for k in 0..t.count() {
                let hash = ndelta_sha256::sha256(t.hashed(data, k));
                data[t.slots + 32 * k..t.slots + 32 * k + 32].copy_from_slice(&hash);
            }
            continue;
        }
        let jobs = t.count().div_ceil(CHUNK_PAGES);
        let threads = crate::decode_threads(jobs, (jobs, HASH_WORK * t.limit as u64 / 1000));
        let hashes = t.hashes(data, threads);
        data[t.slot_bytes()].copy_from_slice(&hashes);
    }
    Ok(())
}

/// Conservative byte estimate of an `alloc::collections::BTreeMap<usize, [u8; 32]>` holding
/// `entries` hashes (each non-root leaf holds 5..=11 entries in ~464 bytes, plus internal nodes:
/// worst-case ~107 bytes/entry after a single 464-byte root leaf).
#[cfg(feature = "std")]
const fn hash_mem(entries: usize) -> usize {
    if entries == 0 { 0 } else { 512usize.saturating_add(entries.saturating_mul(128)) }
}

/// Live page hashes (`None` once a signature validation refusal has latched) and the bytes
/// currently charged to [`Signing::hold`].
#[cfg(feature = "std")]
type HashCache = (Option<alloc::collections::BTreeMap<usize, [u8; 32]>>, usize);

/// The page hashes of `tables` as a streaming decode computes them ([`crate::stream`]): the
/// workers hash the pages inside the segments they decoded, the writing thread the others,
/// and it writes the hashes into the slots as it reaches them.
#[cfg(feature = "std")]
pub(crate) struct Signing<'t, 'h> {
    tables: &'t [Table],
    /// Each table's first page among all the tables' pages.
    first: Vec<usize>,
    /// Active hold that `hashes` memory is charged to when a finite `max_memory` is set.
    hold: Option<&'h crate::sync::Hold<'h>>,
    /// The hashes of the pages hashed so far (`None` once a signature validation refusal has
    /// latched, so the map is freed and no worker can repopulate it), together with the bytes
    /// currently charged to `hold`. Kept as pages are decoded, not by declared size (review 2,
    /// finding 5), and bounded by `max_memory` via [`Self::reserve`] (council r27, Astra F2).
    hashes: crate::sync::Lock<HashCache>,
}

#[cfg(feature = "std")]
impl<'t> Signing<'t, '_> {
    /// As [`fill`] accepts `tables` for decoded data of `size` bytes.
    pub(crate) fn new(tables: &'t [Table], size: usize) -> Result<Self, Error> {
        check(tables, size)?;
        let first: Vec<usize> = tables.iter().scan(0, |n, t| Some(core::mem::replace(n, *n + t.count()))).collect();
        Ok(Self {
            tables,
            first,
            hold: None,
            hashes: crate::sync::Lock::new((Some(alloc::collections::BTreeMap::new()), 0)),
        })
    }

    /// Binds this `Signing` instance to `hold` so [`Self::reserve`] charges cached hashes against
    /// the decode's memory budget and releases them as slots are written or on refusal.
    pub(crate) fn with_hold<'a>(self, hold: &'a crate::sync::Hold<'a>) -> Signing<'t, 'a> {
        Signing { tables: self.tables, first: self.first, hold: Some(hold), hashes: self.hashes }
    }

    /// Returns how many charged bytes are no longer needed for `state` and deducts them from
    /// `state.1`. Call [`Self::give_freed`] with the returned count after dropping the lock.
    #[inline(never)]
    fn take_freed(&self, state: &mut HashCache) -> usize {
        if let Some(hashes) = &mut state.0
            && hashes.is_empty()
        {
            hashes.clear();
        }
        if self.hold.is_none() {
            return 0;
        }
        let want = state.0.as_ref().map_or(0, |h| hash_mem(h.len()));
        let freed = state.1.saturating_sub(want);
        state.1 -= freed;
        freed
    }

    fn give_freed(&self, freed: usize) {
        if let (Some(hold), true) = (self.hold, freed > 0) {
            hold.give(freed);
        }
    }

    /// Clears the hash cache on refusal and releases its budget charge so neither in-flight nor
    /// subsequent worker calls can retain or add hashes while inner validation completes.
    #[inline(never)]
    pub(crate) fn refuse(&self) {
        let freed = {
            let mut state = self.hashes.lock();
            state.0 = None;
            self.take_freed(&mut state)
        };
        self.give_freed(freed);
    }

    /// Reserves budget from `lim` (charged to `self.hold`) for the new page hashes that writing
    /// `at..at + len` will add to `hashes`, before allocating them.
    pub(crate) fn reserve(&self, at: usize, len: usize, lim: crate::Lim<'_>) -> Result<(), Error> {
        let Some(hold) = self.hold else { return Ok(()) };
        if !lim.limited() {
            return Ok(());
        }
        let end = at + len;
        let need = {
            let state = self.hashes.lock();
            let Some(hashes) = &state.0 else { return Ok(()) };
            let across = self.across(at).is_some_and(|(k, r)| r.end <= end && !hashes.contains_key(&k));
            let inside = self.pages(at, end).filter(|(k, _)| !hashes.contains_key(k)).count();
            let target = hash_mem(hashes.len().saturating_add(usize::from(across)).saturating_add(inside));
            target.saturating_sub(state.1)
        };
        if need > 0 {
            lim.charge(hold, need)?;
            let give = {
                let mut state = self.hashes.lock();
                if state.0.is_some() {
                    state.1 = state.1.saturating_add(need);
                    0
                } else {
                    need
                }
            };
            self.give_freed(give);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn cached_hashes(&self) -> usize {
        self.hashes.lock().0.as_ref().map_or(0, alloc::collections::BTreeMap::len)
    }

    /// The pages, each as its index among all and its bytes, that lie wholly in `at..end`.
    fn pages(&self, at: usize, end: usize) -> impl Iterator<Item = (usize, core::ops::Range<usize>)> + '_ {
        self.tables.iter().zip(&self.first).flat_map(move |(&t, &first)| {
            (at.saturating_sub(t.start).div_ceil(t.page())..t.count())
                .map(move |k| (first + k, t.start + k * t.page()..t.start + t.limit.min((k + 1) * t.page())))
                .take_while(move |(_, r)| r.end <= end)
        })
    }

    /// The page that `at` lies inside of (not at its start), if any.
    fn across(&self, at: usize) -> Option<(usize, core::ops::Range<usize>)> {
        self.tables.iter().zip(&self.first).find_map(|(&t, &first)| {
            let k = at.checked_sub(t.start).filter(|&d| d < t.limit && d % t.page() != 0)? >> t.page_log;
            Some((first + k, t.start + k * t.page()..t.start + t.limit.min((k + 1) * t.page())))
        })
    }

    /// Hashes the pages wholly inside `data`, the final data from `at` on, that are not yet;
    /// on as many threads as the work is worth if `spread`.
    pub(crate) fn hash_inside(&self, at: usize, data: &[u8], spread: bool) {
        let todo: Vec<_> = {
            let state = self.hashes.lock();
            let Some(hashes) = &state.0 else { return };
            self.pages(at, at + data.len()).filter(|(k, _)| !hashes.contains_key(k)).collect()
        };
        if todo.is_empty() {
            return;
        }
        let jobs = todo.len().div_ceil(CHUNK_PAGES);
        let work = HASH_WORK * todo.iter().map(|(_, r)| r.len() as u64).sum::<u64>() / 1000;
        let threads = if spread { crate::decode_threads(jobs, (jobs, work)) } else { 1 };
        let found = crate::parallel(jobs, threads, |c| {
            todo[c * CHUNK_PAGES..todo.len().min((c + 1) * CHUNK_PAGES)]
                .iter()
                .map(|(k, r)| (*k, ndelta_sha256::sha256(&data[r.start - at..r.end - at])))
                .collect::<Vec<_>>()
        });
        let mut state = self.hashes.lock();
        if let Some(hashes) = &mut state.0 {
            hashes.extend(found.into_iter().flatten());
        }
    }

    /// Forgets the hashes of the pages that overlap `changed` (rewritten since they were hashed).
    pub(crate) fn forget(&self, changed: core::ops::Range<usize>) {
        let freed = {
            let mut state = self.hashes.lock();
            let Some(hashes) = &mut state.0 else { return };
            for (&t, &first) in self.tables.iter().zip(&self.first) {
                let (from, to) = (changed.start.max(t.start), changed.end.min(t.start + t.limit));
                if from < to {
                    let pages = first + ((from - t.start) >> t.page_log)..first + (to - t.start).div_ceil(t.page());
                    let gone: Vec<usize> = hashes.range(pages).map(|(&k, _)| k).collect();
                    for k in gone {
                        hashes.remove(&k);
                    }
                }
            }
            self.take_freed(&mut state)
        };
        self.give_freed(freed);
    }

    /// Writes `data`, the final data from `at` on, after `carry`, the bytes before it of the page
    /// `at` is inside of: hashes the pages it completes that are not yet (with that page from
    /// `carry`), puts the hashes into the slots it holds, and leaves in `carry` the bytes of the
    /// page its end is inside of. Returns `Ok(false)` on a signature validation refusal (non-zero
    /// slot, missing hash, or carry mismatch) after clearing the hash cache so the caller can
    /// finish checking the inner delta before reporting `Error::Corrupt`, while propagating real
    /// `out` I/O errors directly.
    pub(crate) fn write(
        &self,
        at: usize,
        data: &[u8],
        carry: &mut Vec<u8>,
        out: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let end = at + data.len();
        if let Some((k, r)) = self.across(at).filter(|(_, r)| r.end <= end) {
            if carry.len() != at - r.start {
                self.refuse();
                return Ok(false);
            }
            #[allow(clippy::disallowed_methods)] // at most a page (64 KiB)
            carry.extend_from_slice(&data[..r.end - at]);
            let mut state = self.hashes.lock();
            if let Some(hashes) = &mut state.0 {
                #[allow(clippy::disallowed_methods)] // one a page of the tables' (4 KiB at least each) of the output
                hashes.entry(k).or_insert_with(|| ndelta_sha256::sha256(carry));
            }
        }
        self.hash_inside(at, data, true);
        match self.across(end) {
            #[allow(clippy::disallowed_methods)] // at most a page (64 KiB)
            Some((_, r)) if r.start < at => carry.extend_from_slice(data),
            Some((_, r)) => *carry = data[r.start - at..].to_vec(),
            None => carry.clear(),
        }
        // The slots in `data`, in order: all their pages lie before them.
        let mut from = at;
        while let Some((t, first)) = self
            .tables
            .iter()
            .zip(&self.first)
            .filter(|(t, _)| t.slots < end && from < end.min(t.slot_bytes().end))
            .min_by_key(|(t, _)| t.slots)
        {
            let (s, e) = (t.slots.max(from), t.slot_bytes().end.min(end));
            // The encoder zeroed the slots it leaves to the decoder (FORMAT.md, filter 8).
            if data[s - at..e - at].iter().any(|&b| b != 0) {
                self.refuse();
                return Ok(false);
            }
            out(&data[from - at..s - at])?;
            #[allow(clippy::disallowed_methods)] // the slots of one chunk of the output, at most its bytes
            let mut bytes = Vec::with_capacity(e - s + 64);
            let (missing, freed) = {
                let mut state = self.hashes.lock();
                let Some(hashes) = &mut state.0 else { return Ok(false) };
                let mut missing = false;
                for k in first + (s - t.slots) / 32..first + (e - t.slots).div_ceil(32) {
                    let Some(hash) = hashes.get(&k) else {
                        missing = true;
                        break;
                    };
                    #[allow(clippy::disallowed_methods)] // within its room: the slots of one chunk
                    bytes.extend_from_slice(hash);
                    // A slot written to its end needs its hash no more.
                    let slot = t.slots + 32 * (k - first);
                    if slot + 32 <= e {
                        hashes.remove(&k);
                    }
                }
                if missing {
                    state.0 = None;
                }
                (missing, self.take_freed(&mut state))
            };
            self.give_freed(freed);
            if missing {
                return Ok(false);
            }
            let skip = (s - t.slots) % 32;
            out(&bytes[skip..skip + e - s])?;
            from = e;
        }
        out(&data[from - at..])?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
pub(crate) mod tests {
    use crate::prelude::*;

    /// A thin ARM64 Mach-O image of `pages` 4 KiB pages of code from `seed`, `shift` bytes of
    /// new code at its start (which changes every page after), signed ad hoc as the linker signs.
    pub(crate) fn signed(seed: u64, pages: usize, shift: usize) -> Vec<u8> {
        let mut state = seed;
        let mut out = vec![0u8; 48];
        out[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        out[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        out[12] = 2;
        out[16] = 1;
        out[20] = 16;
        out.extend((0..shift).map(|i| (i * 7) as u8));
        out.extend((0..pages * 4096 - 48 - shift).map(|i| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            if i % 16 < 12 { (i / 64) as u8 } else { (state >> 56) as u8 }
        }));
        sign(&mut out);
        out
    }

    /// Appends an ad hoc signature of all of `image` (one `LC_CODE_SIGNATURE` at 32, as
    /// [`signed`] leaves room for).
    pub(crate) fn sign(image: &mut Vec<u8>) {
        let limit = image.len();
        let n = limit.div_ceil(4096);
        let mut directory = vec![0u8; 96];
        for (at, v) in [(0, 0xfade_0c02), (4, 96 + 32 * n), (8, 0x2_0400), (16, 96), (20, 88), (28, n), (32, limit)] {
            directory[at..at + 4].copy_from_slice(&(v as u32).to_be_bytes());
        }
        directory[36..40].copy_from_slice(&[32, 2, 0, 12]);
        directory[88..92].copy_from_slice(b"test");
        image[32..36].copy_from_slice(&0x1du32.to_le_bytes());
        image[36..40].copy_from_slice(&16u32.to_le_bytes());
        image[40..44].copy_from_slice(&(limit as u32).to_le_bytes());
        image[44..48].copy_from_slice(&((116 + 32 * n) as u32).to_le_bytes());
        for page in image.chunks(4096) {
            directory.extend_from_slice(&ndelta_sha256::sha256(page));
        }
        let mut blob = Vec::new();
        for v in [0xfade_0cc0, 20 + directory.len(), 1, 0, 20] {
            blob.extend_from_slice(&(v as u32).to_be_bytes());
        }
        blob.extend_from_slice(&directory);
        image.extend_from_slice(&blob);
    }

    /// Hashed on this thread straight into the slots (as with a memory limit), the slots are
    /// those written from the threads' hashes: the image's own.
    #[test]
    fn slots_filled_on_one_thread_as_on_several() {
        let image = signed(5, 300, 0);
        let tables = super::tables(&image);
        assert_eq!(tables.len(), 1);
        for one in [true, false] {
            let mut data = image.clone();
            for t in &tables {
                data[t.slot_bytes()].fill(0);
            }
            super::fill(&mut data, &tables, one).unwrap();
            assert!(data == image, "one thread: {one}");
        }
    }

    #[test]
    fn verified_tables_only() {
        let image = signed(1, 12, 0);
        let tables = super::tables(&image);
        assert_eq!(tables.len(), 1);
        assert_eq!(super::verified(&image, tables.clone(), 2), tables);
        let mut wrong = image.clone();
        wrong[9000] ^= 1;
        assert_eq!(super::verified(&wrong, super::tables(&wrong), 1), []);
        // A universal image: two slices, each signed on its own.
        let slices = [signed(2, 3, 0), signed(3, 5, 0)];
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2];
        let mut at = 0x4000;
        for s in &slices {
            for v in [0x0100_000c, 0, at, s.len(), 14] {
                fat.extend_from_slice(&(v as u32).to_be_bytes());
            }
            at = (at + s.len()).next_multiple_of(0x4000);
        }
        for s in &slices {
            fat.resize(fat.len().next_multiple_of(0x4000), 0);
            fat.extend_from_slice(s);
        }
        let tables = super::tables(&fat);
        assert_eq!(super::verified(&fat, tables.clone(), 2).len(), 2);
        let base = signed(4, 8, 0);
        // Level 3 weighs the hashing against an unrelated base's delta; level 5 takes it.
        for level in [3, 5] {
            let delta = crate::encode_one(&base, &fat, crate::Options::level(level));
            if level == 5 {
                assert_eq!(delta[..2], [crate::filter::FILTER_BYTE, crate::filter::MACHO_SIGNATURE as u8]);
            }
            assert_eq!(crate::decode_one(&base, &delta, crate::Lim::none(usize::MAX)).unwrap(), fat);
        }
    }

    #[test]
    fn hashes_left_to_the_decoder() {
        let base = signed(5, 40, 0);
        // A small delta of 40 signed pages keeps them up to level 5: hashing would slow its
        // decoding more than the level's cap allows (`Config::capped`; level 5's 4x of the whole
        // decode a library user pays, without the CLI's writing); level 6 takes the filter. Pages
        // of new code (a larger delta, slower to decode) take it from level 5, never at levels
        // 1-2 (levels 3-4: as the price and the model decide).
        for (seed, from, sure) in [(5, 6, 1..=6), (6, 5, 1..=2)] {
            let new = signed(seed, 40, 24);
            for level in 1..=6 {
                let options = crate::Options::level(level).threads(2);
                let delta = crate::encode_one(&base, &new, options);
                let filtered = delta[0] == crate::filter::FILTER_BYTE;
                if sure.contains(&level) || level >= from {
                    assert_eq!(filtered, level >= from, "level {level}");
                }
                assert_eq!(crate::decode_one(&base, &delta, crate::Lim::none(usize::MAX)).unwrap(), new);
                let (mut b, mut n) = (base.clone(), new.clone());
                assert_eq!(crate::encode_with_mut(&mut b, &mut n, options), delta);
                assert!(b == base && n == new);
                #[cfg(any(feature = "std", feature = "containers"))]
                assert_eq!(crate::decode_one_mut(&mut b, &delta, crate::Lim::none(usize::MAX)).unwrap(), new);
                assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
                if filtered {
                    let plain = crate::encode_inner(&base, &new, options).0;
                    assert!(delta.len() + 40 * 32 - 64 < plain.len(), "level {level}: {} {}", delta.len(), plain.len());
                }
            }
        }
        // `Options::codesign(true/false)` overrides the level default (ENC-01).
        let new = signed(6, 40, 24);
        let l2_default = crate::encode_one(&base, &new, crate::Options::level(2));
        let l2_forced = crate::encode_one(&base, &new, crate::Options::level(2).codesign(true));
        assert_ne!(l2_default.get(..2), Some(&[crate::filter::FILTER_BYTE, crate::filter::MACHO_SIGNATURE as u8][..]));
        assert_eq!(l2_forced.get(..2), Some(&[crate::filter::FILTER_BYTE, crate::filter::MACHO_SIGNATURE as u8][..]));
        assert_eq!(crate::decode_one(&base, &l2_forced, crate::Lim::none(usize::MAX)).unwrap(), new);
        let l5_default = crate::encode_one(&base, &new, crate::Options::level(5));
        let l5_disabled = crate::encode_one(&base, &new, crate::Options::level(5).codesign(false));
        assert_eq!(l5_default.get(..2), Some(&[crate::filter::FILTER_BYTE, crate::filter::MACHO_SIGNATURE as u8][..]));
        assert_ne!(l5_disabled.get(..2), Some(&[crate::filter::FILTER_BYTE, crate::filter::MACHO_SIGNATURE as u8][..]));
        assert_eq!(crate::decode_one(&base, &l5_disabled, crate::Lim::none(usize::MAX)).unwrap(), new);
    }

    #[test]
    fn bad_tables_refused() {
        let base = vec![7u8; 9000];
        let new: Vec<u8> = (0..20_000u32).map(|i| (i * 31 % 251) as u8).collect();
        // The good table's 4 slots zeroed, as the encoder leaves them.
        let mut zeroed = new.clone();
        zeroed[16_484..16_484 + 4 * 32].fill(0);
        let inner = crate::encode_inner(&base, &zeroed, crate::Options::level(3)).0;
        // Start, limit, gap to the slots, page log.
        let table = |t: &[&[u64]]| {
            let mut d = vec![crate::filter::FILTER_BYTE, 8];
            crate::write_varint(&mut d, t.len() as u64);
            for v in t.iter().flat_map(|t| t.iter()) {
                crate::write_varint(&mut d, *v);
            }
            d.extend_from_slice(&inner);
            d
        };
        let good = table(&[&[0, 16_384, 100, 12]]);
        let out = crate::decode_one(&base, &good, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(out[..16_484], new[..16_484]);
        assert_eq!(out[16_484..16_484 + 32], ndelta_sha256::sha256(&new[..4096]));
        for bad in [
            table(&[&[0, 16_384, 3900, 12]]),
            table(&[&[0, 16_384, 100, 11]]),
            table(&[&[0, 16_384, 100, 17]]),
            table(&[&[0, 16_384, 100, 200]]),
            table(&[&[0, 0, 100, 12]]),
            table(&[&[0, 8192, 0, 12], &[4096, 4096, 100, 12]]),
            table(&[&[0, 4096, 0, 12], &[0, 4096, 1000, 12]]),
            table(&[&[u64::MAX, 1, 1, 12]]),
            table(&[&[0, 1 << 62, 1 << 62, 12]]),
            table(&[&[1 << 40, 4096, 0, 12]]),
        ] {
            assert!(crate::decode_one(&base, &bad, crate::Lim::none(usize::MAX)).is_err());
        }
        let mut many = vec![crate::filter::FILTER_BYTE, 8, 65];
        many.extend_from_slice(&[0; 300]);
        assert!(crate::decode_one(&base, &many, crate::Lim::none(usize::MAX)).is_err());
        // Filter 8 around filter 8 is not a delta.
        let mut nested = good[..good.len() - inner.len()].to_vec();
        nested.extend_from_slice(&good);
        assert!(crate::decode_one(&base, &nested, crate::Lim::none(usize::MAX)).is_err());
    }

    /// An `LC_CODE_SIGNATURE` load command as the final command with `cmdsize = 0xffffffff` must
    /// keep its signature table on 32-bit targets just as on 64-bit (matching council r20, Astra F1).
    #[test]
    fn macho_last_command_overflow_preserves_signature() {
        let mut image = signed(5, 4, 0);
        // Set ncmds = 1 and cmdsize of the sole LC_CODE_SIGNATURE command (at offset 32) to 0xffffffff.
        image[16..20].copy_from_slice(&1u32.to_le_bytes());
        image[36..40].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        assert_eq!(super::tables(&image).len(), 1);
    }
}
