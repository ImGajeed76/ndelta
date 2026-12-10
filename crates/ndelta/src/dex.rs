//! Android DEX files: references are indices into sorted ID tables (strings, types, protos,
//! fields, methods), and inserting one entry shifts every index after it, in every
//! instruction and table that holds one. The encoder matches the entries of both versions by
//! content and sends, for each table, where each base entry went (runs of equal shifts, a few
//! hundred bytes); both sides then rewrite the base's references into the new version's
//! numbering, and the delta of the new file against that base finds code that only moved its
//! references unchanged.

use crate::prelude::*;

use alloc::collections::BTreeMap;
use core::cell::Cell;

use crate::grow::Grow;
use crate::{Error, read_varint, write_varint};

/// The ID tables, in the order their maps are sent.
const STRING: usize = 0;
const TYPE: usize = 1;
const PROTO: usize = 2;
const FIELD: usize = 3;
const METHOD: usize = 4;
const SPACES: usize = 5;

/// "No index" in class definitions.
const NO_INDEX: u32 = 0xffff_ffff;

fn u16_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from(u16::from_le_bytes(data.get(i..i.wrapping_add(2))?.try_into().ok()?)))
}

fn u32_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(i..i.wrapping_add(4))?.try_into().ok()?))
}

fn at(data: &[u8], i: usize) -> Option<usize> {
    usize::try_from(u32_at(data, i)?).ok()
}

/// An unsigned LEB128 value at `i` (at most 5 bytes), and where it ends.
fn uleb(data: &[u8], mut i: usize) -> Option<(u32, usize)> {
    let first = *data.get(i)?;
    if first < 0x80 {
        return Some((u32::from(first), i + 1));
    }
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let b = *data.get(i)?;
        i += 1;
        value |= u32::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some((value, i));
        }
    }
    None
}

/// Whether `data` starts like a DEX file.
pub(crate) fn is_dex(data: &[u8]) -> bool {
    data.len() >= 0x70
        && data[..4] == *b"dex\n"
        && data[4..7].iter().all(u8::is_ascii_digit)
        && data[7] == 0
}

/// Sizes and offsets of the ID tables.
struct Tables {
    counts: [usize; SPACES],
    offsets: [usize; SPACES],
    classes: usize,
    classes_off: usize,
}

/// Entry sizes of the ID tables.
const ENTRY: [usize; SPACES] = [4, 4, 12, 8, 8];

impl Tables {
    fn read(data: &[u8]) -> Option<Self> {
        if !is_dex(data) {
            return None;
        }
        let mut counts = [0; SPACES];
        let mut offsets = [0; SPACES];
        for k in 0..SPACES {
            counts[k] = at(data, 0x38 + 8 * k)?;
            offsets[k] = at(data, 0x3c + 8 * k)?;
            let end = offsets[k].checked_add(counts[k].checked_mul(ENTRY[k])?)?;
            if end > data.len() {
                return None;
            }
        }
        let classes = at(data, 0x60)?;
        let classes_off = at(data, 0x64)?;
        if classes_off.checked_add(classes.checked_mul(32)?)? > data.len() {
            return None;
        }
        Some(Self {
            counts,
            offsets,
            classes,
            classes_off,
        })
    }

    fn entry(&self, space: usize, i: usize) -> usize {
        self.offsets[space] + ENTRY[space] * i
    }
}

/// The raw little-endian `u16` type-index bytes of the type list at `off` (empty for 0).
fn type_list(data: &[u8], off: usize) -> Option<&[u8]> {
    if off == 0 {
        return Some(&[]);
    }
    let n = at(data, off)?;
    let start = off.checked_add(4)?;
    let end = start.checked_add(n.checked_mul(2)?)?;
    data.get(start..end)
}

/// Content keys of every entry of each table, as needed to match them: a string's bytes; a
/// type's string; a proto's return type, parameter-list offset and borrowed parameter bytes;
/// a field's class, type and name; a method's class, proto and name. References are indices of
/// the same file.
struct Keys<'a> {
    strings: Vec<&'a [u8]>,
    types: Vec<u32>,
    protos: Vec<(u32, u32, &'a [u8])>,
    fields: Vec<[u32; 3]>,
    methods: Vec<[u32; 3]>,
}

impl<'a> Keys<'a> {
    fn read(data: &'a [u8], t: &Tables) -> Option<Self> {
        let scan_budget = data.len().saturating_mul(4);
        let mut scanned = 0usize;
        let mut str_cache: BTreeMap<u32, u32> = BTreeMap::new();
        // Within what a `Vec` holds (32-bit targets: a 1 GiB string table, 8 bytes an entry of
        // 4, panicked; council round 14 sweep): else no maps.
        let mut strings: Vec<&'a [u8]> = crate::held(t.counts[STRING]).ok()?;
        for i in 0..t.counts[STRING] {
            let off_u32 = u32_at(data, t.entry(STRING, i))?;
            let s = if let Some(&prev) = str_cache.get(&off_u32) {
                strings[prev as usize]
            } else {
                let off = usize::try_from(off_u32).ok()?;
                let (_, start) = uleb(data, off)?;
                let tail = data.get(start..)?;
                let s = &tail[..tail.iter().position(|&b| b == 0)?];
                #[allow(clippy::cast_possible_truncation)]
                #[allow(clippy::disallowed_methods)] // one a string of the base read (an entry of 4 bytes of it each)
                str_cache.insert(off_u32, strings.len() as u32);
                s
            };
            // Every ID its string's bytes, a repeated offset's too: the maps compare them once an
            // ID (n IDs of one n-byte string cost n^2; council round 17, Neon M2, Opus2 M2).
            scanned = scanned.saturating_add(s.len() + 1);
            if scanned > scan_budget {
                return None;
            }
            #[allow(clippy::disallowed_methods)] // within its room: `counts[STRING]`
            strings.push(s);
        }
        let types = (0..t.counts[TYPE])
            .map(|i| u32_at(data, t.entry(TYPE, i)))
            .collect::<Option<Vec<_>>>()?;
        // Each proto its list's bytes from the budget too: the maps compare them whole as they
        // are interned (overlapping lists of the new file cost n^2; council round 17, Neon M2).
        let protos = (0..t.counts[PROTO])
            .map(|i| {
                let e = t.entry(PROTO, i);
                let off_u32 = u32_at(data, e + 8)?;
                let off = usize::try_from(off_u32).ok()?;
                let list = type_list(data, off)?;
                scanned = scanned.saturating_add(list.len());
                (scanned <= scan_budget).then_some((u32_at(data, e + 4)?, off_u32, list))
            })
            .collect::<Option<Vec<_>>>()?;
        let triple = |space: usize, i: usize| {
            let e = t.entry(space, i);
            Some([u16_at(data, e)?, u16_at(data, e + 2)?, u32_at(data, e + 4)?])
        };
        let fields = (0..t.counts[FIELD])
            .map(|i| triple(FIELD, i))
            .collect::<Option<Vec<_>>>()?;
        let methods = (0..t.counts[METHOD])
            .map(|i| triple(METHOD, i))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            strings,
            types,
            protos,
            fields,
            methods,
        })
    }
}

/// Where each base entry of each table went in the new file (`None`: removed), and where the
/// items of the data section went ([`Offsets`]).
pub(crate) struct Maps([Vec<Option<u32>>; SPACES], Offsets);

impl Maps {
    /// Whether every base entry kept its index or is gone (references to it stay as they
    /// are) and every item its offset: remapping would change nothing. A changed string of a
    /// light update (a version name) is gone from the new file without moving the others.
    pub(crate) fn is_identity(&self) -> bool {
        self.1.0.is_empty()
            && self.0.iter().all(|map| {
                map.iter()
                    .enumerate()
                    .all(|(i, &m)| m.is_none_or(|m| usize::try_from(m).ok() == Some(i)))
            })
    }

    fn get(&self, space: usize, index: u32) -> Option<u32> {
        self.0[space].get(usize::try_from(index).ok()?).copied().flatten()
    }
}

/// The data section's offset map: runs of a first base offset and the shift (new minus base
/// offset, modulo 2^32) of every offset from there to the next run's start, by start; offsets
/// before the first run stay. Inserting or resizing an item moves every item after it, and so
/// changes every offset to them: of string data, type lists, class data, code items, debug
/// info, annotations and static values.
/// The second field is the count of runs starting at or below the offset looked up last:
/// offsets mostly come in increasing order.
#[derive(Default)]
struct Offsets(Vec<(u32, u32)>, Cell<usize>);

impl Offsets {
    /// Where the item at base offset `off` went.
    fn get(&self, off: u32) -> u32 {
        let runs = &self.0[..];
        let mut k = self.1.get().min(runs.len());
        if k > 0 && runs[k - 1].0 > off {
            k = runs[..k].partition_point(|r| r.0 <= off);
        } else if runs.get(k).is_some_and(|r| r.0 <= off) {
            k += 1;
            if runs.get(k).is_some_and(|r| r.0 <= off) {
                k += 1 + runs[k + 1..].partition_point(|r| r.0 <= off);
            }
        }
        self.1.set(k);
        match k.checked_sub(1) {
            None => off,
            Some(j) => off.wrapping_add(runs[j].1),
        }
    }

    /// The map moving the base offset of each of `anchors` (base offset in the high half, new
    /// in the low) to its new one, the one most often paired with it where there are several
    /// (items shared by several others, as debug info): a run starts at each anchor whose shift
    /// differs from the one before.
    /// Its lists grow fallibly: `None` where they cannot be held (32-bit targets: 16 bytes an
    /// offset kept on i686 against 12 an anchor; council round 17, Neon M3).
    #[allow(clippy::cast_possible_truncation)]
    fn from_anchors(mut anchors: Vec<(u64, u32)>) -> Option<Self> {
        anchors.sort_unstable_by_key(|&(a, _)| a);
        let mut kept: Vec<(u64, u64)> = Vec::new();
        for same in anchors.chunk_by(|a, b| a.0 == b.0) {
            let count = same.iter().fold(0u64, |acc, &(_, w)| acc.saturating_add(u64::from(w)));
            match kept.last_mut() {
                Some(last) if last.0 >> 32 == same[0].0 >> 32 => {
                    if count > last.1 {
                        *last = (same[0].0, count);
                    }
                }
                _ => kept.grown((same[0].0, count)).ok()?,
            }
        }
        let mut runs = Vec::new();
        let mut shift = 0;
        for (b, n) in kept.into_iter().map(|(a, _)| ((a >> 32) as u32, a as u32)) {
            if n.wrapping_sub(b) != shift {
                shift = n.wrapping_sub(b);
                runs.grown((b, shift)).ok()?;
            }
        }
        Some(Self(runs, Cell::new(0)))
    }

    /// Rewrites the u32 offset at `at` in `out` (read in `base`; 0, no item, stays).
    fn put(&self, base: &[u8], out: &mut [u8], at: usize) {
        if let Some(off) = u32_at(base, at).filter(|&o| o != 0 && !self.0.is_empty()) {
            out[at..at + 4].copy_from_slice(&self.get(off).to_le_bytes());
        }
    }

    /// Moves the offsets of the base's ID and class definition tables, of the code items at
    /// `codes` (debug info) and the class data's code offsets at `ulebs` into `out`.
    fn move_tables(&self, base: &[u8], out: &mut [u8], t: &Tables, codes: &[u32], ulebs: &[u32]) {
        for i in 0..t.counts[STRING] {
            self.put(base, out, t.entry(STRING, i));
        }
        for i in 0..t.counts[PROTO] {
            self.put(base, out, t.entry(PROTO, i) + 8);
        }
        for f in [12, 20, 24, 28] {
            for i in 0..t.classes {
                self.put(base, out, t.classes_off + 32 * i + f);
            }
        }
        for &code in codes {
            if let Some(p) = usize::try_from(code).ok().and_then(|c| c.checked_add(8)) {
                self.put(base, out, p);
            }
        }
        for pos in ulebs.iter().filter_map(|&p| usize::try_from(p).ok()) {
            if let Some((code, end)) = uleb(base, pos) {
                uleb_into(&mut out[pos..end], self.get(code));
            }
        }
    }
}

/// Offsets of matched items in a base and a new file, as [`maps`] finds them.
struct Anchors<'a> {
    base: &'a [u8],
    new: &'a [u8],
    /// The base offset in the high half, the new one in the low, with multiplicity.
    found: Vec<(u64, u32)>,
    /// The new class's methods or annotations being paired: key and offset, sorted.
    keyed: Vec<(u64, u32)>,
    /// Count of `[base_off, new_off, kind]` pairs for `class_data_item` (0) and ann dirs (1),
    /// walked once in [`finish`] with their exact multiplicity.
    seen: BTreeMap<[u32; 3], u32>,
    /// The steps the walks may still take (a list entry, a field or method walked or paired):
    /// one for each byte of the two files, and none once spent, when there are no maps. Real
    /// files took at most 0.039 a byte (106 pairs of 9 apps' DEX files); lists of lists shared
    /// by many entries were walked once per entry, and a 50 KB pair asked for 8 * 10^9 pairs
    /// (cubic; C20 sweep N5).
    left: Option<u64>,
}

impl<'a> Anchors<'a> {
    /// None found yet in `base` and `new`, with a step for each of their bytes.
    fn new(base: &'a [u8], new: &'a [u8]) -> Self {
        Self { base, new, found: Vec::new(), keyed: Vec::new(), seen: BTreeMap::new(), left: Some(base.len() as u64 + new.len() as u64) }
    }

    /// Takes `n` of the walks' steps: false once they are spent.
    fn spend(&mut self, n: u64) -> bool {
        self.left = self.left.and_then(|left| left.checked_sub(n));
        self.left.is_some()
    }

    /// Notes the offsets at `b` in the base and `n` in the new file, if both are items.
    fn at(&mut self, b: usize, n: usize, weight: u32) {
        self.pair(u32_at(self.base, b), u32_at(self.new, n), weight);
    }

    /// Notes the offsets `b` and `n`, if both are items; where that cannot be held (32-bit
    /// targets: past what a `Vec` holds, 16 bytes an offset on wasm32), no maps.
    fn pair(&mut self, b: Option<u32>, n: Option<u32>, weight: u32) {
        if let (Some(b), Some(n)) = (b, n)
            && b != 0
            && n != 0
            && self.found.grown((u64::from(b) << 32 | u64::from(n), weight)).is_err()
        {
            self.left = None;
        }
    }

    /// Pairs the entries of the offset lists (u32 count, then u32 offsets) at `b` and `n` one by
    /// one if they are as long: annotation sets, or with `depth` 1 set lists, whose sets are
    /// paired in turn.
    fn lists(&mut self, b: Option<u32>, n: Option<u32>, depth: u32, weight: u32) {
        let (Some(b), Some(n)) = (b.and_then(|b| usize::try_from(b).ok()), n.and_then(|n| usize::try_from(n).ok())) else {
            return;
        };
        let Some(len) = at(self.base, b).filter(|&len| b != 0 && n != 0 && at(self.new, n) == Some(len)) else {
            return;
        };
        for k in 0..len {
            let (Some(x), Some(y)) = (u32_at(self.base, b + 4 + 4 * k), u32_at(self.new, n + 4 + 4 * k)) else {
                return;
            };
            if !self.spend(1) {
                return;
            }
            self.pair(Some(x), Some(y), weight);
            if depth > 0 {
                self.lists(Some(x), Some(y), depth - 1, weight);
            }
        }
    }

    /// The class definitions at `b` and `n` (of the same class): their type lists, class data,
    /// static values, code items, debug info and annotations.
    fn class(&mut self, b: usize, n: usize) {
        let (base, new) = (self.base, self.new);
        for f in [12, 20, 24, 28] {
            self.at(b + f, n + f, 1);
        }
        if let (Some(bo), Some(no)) = (u32_at(base, b + 24).filter(|&d| d != 0), u32_at(new, n + 24).filter(|&d| d != 0)) {
            #[allow(clippy::disallowed_methods)] // encoder: one a class definition of the base (32 bytes each)
            let e = self.seen.entry([bo, no, 0]).or_insert(0);
            *e = e.saturating_add(1);
        }
        if let (Some(pb), Some(pn)) = (u32_at(base, b + 20).filter(|&d| d != 0), u32_at(new, n + 20).filter(|&d| d != 0)) {
            #[allow(clippy::disallowed_methods)] // encoder: one a class definition of the base (32 bytes each)
            let e = self.seen.entry([pb, pn, 1]).or_insert(0);
            *e = e.saturating_add(1);
        }
    }

    /// Walks each distinct `class_data_item` and annotation-directory pair once with its exact
    /// multiplicity from [`class`]. The methods and entries it keys grow fallibly: where they
    /// cannot be held (32-bit targets), no maps (council round 16, Neon M3).
    fn finish(&mut self, maps: &Maps) {
        let (base, new) = (self.base, self.new);
        let mut keyed = core::mem::take(&mut self.keyed);
        let seen = core::mem::take(&mut self.seen);
        let find = |keyed: &[(u64, u32)], key: u64| keyed.binary_search_by_key(&key, |e| e.0).ok().map(|k| keyed[k].1);
        // Annotation directories: the class's set, then per field, method and parameter list
        // (keyed by kind and index).
        let entries = |data: &[u8], p: usize, f: &mut dyn FnMut(u64, usize)| -> Option<()> {
            if p > data.len() {
                return None;
            }
            let mut q = p + 16;
            for k in 0..3 {
                for _ in 0..at(data, p + 4 + 4 * k)? {
                    f((k as u64) << 32 | u64::from(u32_at(data, q)?), q + 4);
                    q = q.checked_add(8)?;
                }
            }
            Some(())
        };
        let (mut cached_bo, mut base_methods) = (None, Vec::new());
        for ([bo_u32, no_u32, kind], weight) in seen {
            let (Ok(bo), Ok(no)) = (usize::try_from(bo_u32), usize::try_from(no_u32)) else {
                continue;
            };
            if kind == 0 {
                // The new class data walked, and the base's methods paired (their steps spent as
                // their counts are read).
                keyed.clear();
                let mut full = false;
                class_methods(new, no, &mut self.left, |m, code, _, _| full |= keyed.grown((u64::from(m), code)).is_err());
                keyed.sort_unstable();
                if cached_bo != Some(bo) {
                    base_methods.clear();
                    class_methods(base, bo, &mut self.left, |m, code, _, _| full |= base_methods.grown((m, code)).is_err());
                    cached_bo = Some(bo);
                }
                // The base's methods paired: a step each, for every class sharing them too (they were
                // paired again for free: classes x methods; council round 17, Neon H1).
                if full || !self.spend(base_methods.len() as u64) {
                    self.left = None;
                    break;
                }
                for &(m, code) in &base_methods {
                    let Some(to) = maps.get(METHOD, m).and_then(|m| find(&keyed, u64::from(m))) else { continue };
                    if code != 0 && to != 0 {
                        self.pair(Some(code), Some(to), weight);
                        if let (Some(code), Some(to)) = (
                            usize::try_from(code).ok().and_then(|c| c.checked_add(8)),
                            usize::try_from(to).ok().and_then(|c| c.checked_add(8)),
                        ) {
                            self.at(code, to, weight);
                        }
                    }
                }
            } else {
                self.lists(u32_at(base, bo), u32_at(new, no), 0, weight);
                keyed.clear();
                let (mut walked, mut full) = (0, false);
                entries(new, no, &mut |key, at| {
                    walked += 1;
                    full |= keyed.grown_from(u32_at(new, at).map(|off| (key, off))).is_err();
                });
                if full {
                    self.left = None;
                }
                if !self.spend(walked) {
                    break;
                }
                keyed.sort_unstable();
                entries(base, bo, &mut |key, at| {
                    if !self.spend(1) {
                        return;
                    }
                    let space = if key >> 32 == 0 { FIELD } else { METHOD };
                    #[allow(clippy::cast_possible_truncation)]
                    let Some(to) = maps.get(space, key as u32).and_then(|i| find(&keyed, key >> 32 << 32 | u64::from(i))) else {
                        return;
                    };
                    self.pair(u32_at(base, at), Some(to), weight);
                    self.lists(u32_at(base, at), Some(to), u32::from(key >> 32 == 2), weight);
                });
            }
        }
        self.keyed = keyed;
    }
}

/// The first index of each key.
#[allow(clippy::cast_possible_truncation)]
fn index<K: Ord>(keys: impl Iterator<Item = K>) -> BTreeMap<K, u32> {
    let mut map = BTreeMap::new();
    for (i, k) in keys.enumerate() {
        #[allow(clippy::disallowed_methods)] // encoder: one a key of a table held (`tables_held`)
        map.entry(k).or_insert(i as u32);
    }
    map
}

/// Matches the entries of the base's ID tables to the new file's, by content, and the items of
/// their data sections by those; none for equal files.
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // encoder: one a proto of the base and its parameters, bytes of the base
pub(crate) fn maps(base: &[u8], new: &[u8]) -> Option<Maps> {
    if base == new {
        return None;
    }
    let (tb, tn) = (Tables::read(base)?, Tables::read(new)?);
    // Within what `Vec`s hold ([`tables_held`]): else no maps.
    if !tables_held(&tb, &tn) {
        return None;
    }
    let (kb, kn) = (Keys::read(base, &tb)?, Keys::read(new, &tn)?);
    let strings = index(kn.strings.iter().copied());
    let smap: Vec<Option<u32>> = kb.strings.iter().map(|s| strings.get(s).copied()).collect();
    let s = |i: u32| smap.get(i as usize).copied().flatten();
    let types = index(kn.types.iter().copied());
    let tmap: Vec<Option<u32>> = kb
        .types
        .iter()
        .map(|&name| types.get(&s(name)?).copied())
        .collect();
    let t = |i: u32| tmap.get(i as usize).copied().flatten();
    // Deduplicate aliased type_list offsets on both sides so protos sharing a large parameter
    // list stay O(N) in memory and time.
    let mut new_param_ids: BTreeMap<u32, u32> = BTreeMap::new();
    let mut param_intern: BTreeMap<&[u8], u32> = BTreeMap::new();
    let mut protos: BTreeMap<[u32; 3], u32> = BTreeMap::new();
    for (i, &(ret, off, slice)) in kn.protos.iter().enumerate() {
        let pid = *new_param_ids.entry(off).or_insert_with(|| {
            let next = param_intern.len() as u32;
            *param_intern.entry(slice).or_insert(next)
        });
        protos.entry([ret, pid, 0]).or_insert(i as u32);
    }
    let mut base_param_ids: BTreeMap<u32, u32> = BTreeMap::new();
    let mut translated = Vec::new();
    let mut translate_budget = base.len().saturating_mul(4);
    let mut pmap = Vec::with_capacity(kb.protos.len());
    for &(ret, off, slice) in &kb.protos {
        let raw_pid = if let Some(&cached) = base_param_ids.get(&off) {
            cached
        } else {
            if slice.len() > translate_budget {
                return None;
            }
            translate_budget -= slice.len();
            translated.clear();
            translated.reserve(slice.len());
            let mut ok = true;
            for &[lo, hi] in slice.as_chunks::<2>().0 {
                let old = u32::from(u16::from_le_bytes([lo, hi]));
                let Some(mapped) = t(old).and_then(|m| u16::try_from(m).ok()) else {
                    ok = false;
                    break;
                };
                translated.extend_from_slice(&mapped.to_le_bytes());
            }
            let id = if ok { param_intern.get(translated.as_slice()).copied().unwrap_or(NO_INDEX) } else { NO_INDEX };
            base_param_ids.insert(off, id);
            id
        };
        let pid = (raw_pid != NO_INDEX).then_some(raw_pid);
        pmap.push(t(ret).zip(pid).and_then(|(r, p)| protos.get(&[r, p, 0]).copied()));
    }
    let p = |i: u32| pmap.get(i as usize).copied().flatten();
    let fields = index(kn.fields.iter().copied());
    let fmap = kb
        .fields
        .iter()
        .map(|&[c, ty, n]| fields.get(&[t(c)?, t(ty)?, s(n)?]).copied())
        .collect();
    let methods = index(kn.methods.iter().copied());
    let mmap = kb
        .methods
        .iter()
        .map(|&[c, pr, n]| methods.get(&[t(c)?, p(pr)?, s(n)?]).copied())
        .collect();
    let mut maps = Maps([smap, tmap, pmap, fmap, mmap], Offsets::default());
    let mut anchors = Anchors::new(base, new);
    for i in 0..tb.counts[STRING] {
        if let Some(n) = maps.get(STRING, i as u32) {
            anchors.at(tb.entry(STRING, i), tn.entry(STRING, n as usize), 1);
        }
    }
    for i in 0..tb.counts[PROTO] {
        if let Some(n) = maps.get(PROTO, i as u32) {
            anchors.at(tb.entry(PROTO, i) + 8, tn.entry(PROTO, n as usize) + 8, 1);
        }
    }
    let classes = index((0..tn.classes).map(|k| u32_at(new, tn.classes_off + 32 * k)));
    for k in 0..tb.classes {
        let e = tb.classes_off + 32 * k;
        if let Some(&n) = u32_at(base, e).and_then(|c| classes.get(&Some(maps.get(TYPE, c)?))) {
            anchors.class(e, tn.classes_off + 32 * n as usize);
        }
    }
    anchors.finish(&maps);
    // None where the steps are spent (they were mapped anyway; council round 17, Neon M3).
    anchors.left?;
    maps.1 = Offsets::from_anchors(anchors.found)?;
    Some(maps)
}

/// Appends the maps: per table a varint count of runs, then per run a varint length and a
/// varint value, 0 for removed entries, else the zigzagged shift (new minus base index)
/// plus one.
#[allow(clippy::disallowed_methods)] // encoder: one run a map entry at most (each an entry of 4 bytes of the DEX at least)
pub(crate) fn write_maps(maps: &Maps, out: &mut Vec<u8>) {
    for space in &maps.0 {
        let value = |(i, m): (usize, &Option<u32>)| {
            m.map_or(0, |m| {
                let shift = i64::from(m) - i64::try_from(i).unwrap_or(0);
                (((shift << 1) ^ (shift >> 63)).cast_unsigned()) + 1
            })
        };
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for v in space.iter().enumerate().map(value) {
            match runs.last_mut() {
                Some((len, last)) if *last == v => *len += 1,
                _ => runs.push((1, v)),
            }
        }
        write_varint(out, runs.len() as u64);
        for (len, v) in runs {
            write_varint(out, len);
            write_varint(out, v);
        }
    }
    write_varint(out, maps.1.0.len() as u64);
    let (mut start, mut shift) = (0u32, 0u32);
    for &(s, d) in &maps.1.0 {
        let z = d.wrapping_sub(shift).cast_signed();
        write_varint(out, u64::from(s - start));
        write_varint(out, u64::from(((z << 1) ^ (z >> 31)).cast_unsigned()));
        (start, shift) = (s, d);
    }
}

/// The varint at `pos` in `data`, moving `pos` past it.
#[inline(never)]
fn next_varint(data: &[u8], pos: &mut usize) -> Result<u64, Error> {
    let (v, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
    *pos += used;
    Ok(v)
}

/// Reads maps for `base`'s tables from `data`, with an offset map after them; their lengths must
/// match the base's tables.
#[cfg(test)]
pub(crate) fn read_maps(data: &[u8], base: &[u8]) -> Result<Maps, Error> {
    let t = Tables::read(base).ok_or(Error::Corrupt)?;
    read_maps_with(data, &t)
}

fn read_maps_with(data: &[u8], t: &Tables) -> Result<Maps, Error> {
    let mut pos = 0;
    let next = |pos: &mut usize| next_varint(data, pos);
    let mut maps: [Vec<Option<u32>>; SPACES] = Default::default();
    for (space, map) in maps.iter_mut().enumerate() {
        // Too large past what a `Vec` holds (as `Keys::read`) or the system gives.
        map.try_reserve_exact(t.counts[space]).map_err(|_| Error::TooLarge)?;
        let runs = next(&mut pos)?;
        for _ in 0..runs {
            let len = usize::try_from(next(&mut pos)?).map_err(|_| Error::Corrupt)?;
            let v = next(&mut pos)?;
            if len > t.counts[space] - map.len() {
                return Err(Error::Corrupt);
            }
            if v == 0 || len == 0 {
                #[allow(clippy::disallowed_methods)] // within its room: `counts[space]` (checked above)
                map.resize(map.len() + len, None);
                continue;
            }
            // The run's first and last new index bound the others.
            let z = v - 1;
            let shift = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
            let i = i64::try_from(map.len()).map_err(|_| Error::Corrupt)?;
            let new = |i: i64| i.checked_add(shift).and_then(|j| u32::try_from(j).ok()).ok_or(Error::Corrupt);
            let (first, last) = (new(i)?, new(i + i64::try_from(len - 1).map_err(|_| Error::Corrupt)?)?);
            map.extend((first..=last).map(Some));
        }
        if map.len() != t.counts[space] {
            return Err(Error::Corrupt);
        }
    }
    // Room for the runs the bytes left can hold, two at least a run, made once (32-bit targets:
    // 2^27 runs in 256 MiB, 8 bytes each, doubled past what a `Vec` holds; council round 15).
    let count = next(&mut pos)?;
    #[allow(clippy::cast_possible_truncation)] // at most the bytes left
    let mut runs = crate::held(count.min((data.len() - pos) as u64 / 2) as usize)?;
    let (mut start, mut shift) = (0u32, 0u32);
    for _ in 0..count {
        let gap = u32::try_from(next(&mut pos)?).map_err(|_| Error::Corrupt)?;
        let z = u32::try_from(next(&mut pos)?).map_err(|_| Error::Corrupt)?;
        start = start.checked_add(gap).ok_or(Error::Corrupt)?;
        shift = shift.wrapping_add((z >> 1) ^ (z & 1).wrapping_neg());
        #[allow(clippy::disallowed_methods)] // within its room: one a 2 bytes of the maps (`held` above)
        runs.push((start, shift));
    }
    if pos != data.len() {
        return Err(Error::Corrupt);
    }
    Ok(Maps(maps, Offsets(runs, Cell::new(0))))
}

/// [`remap`] of `base` by the maps in `table` ([`read_maps`]), what both take besides the copy
/// returned (the caller's to hold) taken from `lim` first.
pub(crate) fn remap_from(table: &[u8], base: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
    let t = Tables::read(base).ok_or(Error::Corrupt)?;
    let maps = t.counts.iter().fold(0usize, |a, &c| a.saturating_add(c.saturating_mul(8)));
    let work = t.counts[PROTO].saturating_add(t.classes.saturating_mul(2)).saturating_mul(12);
    let need = maps.saturating_add(table.len().saturating_mul(12)).saturating_add(work);
    // The code offsets the class data give and where they are: each class's data is walked from
    // its offset, and class data may overlap (a byte read for many). All the chain may still take
    // is held while they are found, at most 24 bytes each (the vectors' growth, the sort), and
    // more is too large.
    let most = lim.avail().saturating_sub(need);
    let _held = lim.take(need.saturating_add(most))?;
    let maps = read_maps_with(table, &t)?;
    remap_steps(base, &maps, most / 24, base.len() as u64).ok_or(Error::TooLarge)
}

/// Code units of each instruction by opcode (payloads apart).
pub(crate) const fn sizes() -> [u8; 256] {
    let mut s = [1u8; 256];
    let twos: [u8; 23] = [
        0x02, 0x05, 0x08, 0x13, 0x15, 0x16, 0x19, 0x1a, 0x1c, 0x1f, 0x20, 0x22, 0x23, 0x29,
        0xfe, 0xff, 0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33,
    ];
    let mut k = 0;
    while k < twos.len() {
        s[twos[k] as usize] = 2;
        k += 1;
    }
    let threes: [u8; 13] = [
        0x03, 0x06, 0x09, 0x14, 0x17, 0x1b, 0x24, 0x25, 0x26, 0x2a, 0x2b, 0x2c, 0xfc,
    ];
    k = 0;
    while k < threes.len() {
        s[threes[k] as usize] = 3;
        k += 1;
    }
    s[0x18] = 5;
    s[0xfa] = 4;
    s[0xfb] = 4;
    s[0xfd] = 3;
    let mut op = 0x34;
    while op < 0x3e {
        s[op] = 2;
        op += 1;
    }
    op = 0x44;
    while op < 0x6e {
        s[op] = 2;
        op += 1;
    }
    op = 0x6e;
    while op < 0x79 {
        s[op] = if op == 0x73 { 1 } else { 3 };
        op += 1;
    }
    op = 0x90;
    while op < 0xb0 {
        s[op] = 2;
        op += 1;
    }
    op = 0xd0;
    while op < 0xe3 {
        s[op] = 2;
        op += 1;
    }
    s
}

/// The table an instruction's index operand (at code unit 1) refers to, and whether it is
/// 32 bits wide.
pub(crate) const fn operand(op: u8) -> Option<(usize, bool)> {
    match op {
        0x1a => Some((STRING, false)),
        0x1b => Some((STRING, true)),
        0x1c | 0x1f | 0x20 | 0x22 | 0x23 | 0x24 | 0x25 => Some((TYPE, false)),
        0x52..=0x6d => Some((FIELD, false)),
        0x6e..=0x72 | 0x74..=0x78 | 0xfa | 0xfb => Some((METHOD, false)),
        0xff => Some((PROTO, false)),
        _ => None,
    }
}

/// Each opcode's code units ([`sizes`], bits 0-2) and index operand ([`operand`]): its table
/// plus one (bits 3-5, 0 for none) and whether it is 32 bits wide (bit 6); bit 7 for nop
/// (payloads start with one). One load and one test per instruction.
#[allow(clippy::cast_possible_truncation)]
const OPCODES: [u8; 256] = {
    let sizes = sizes();
    let mut t = [0u8; 256];
    let mut op = 0;
    while op < 256 {
        t[op] = sizes[op];
        if let Some((space, wide)) = operand(op as u8) {
            t[op] |= (space as u8 + 1) << 3 | if wide { 64 } else { 0 };
        }
        op += 1;
    }
    t[0] |= 0x80;
    t
};

/// The base with its references rewritten into the new file's numbering, where the maps
/// know them: instruction operands, the ID tables' own references, class definitions and
/// type lists, annotations, encoded arrays, annotation directories and method handles
/// ([`Values`]); and its offsets into the data section moved by the offset map. Indices in class
/// data and debug info stay.
#[cfg(test)]
pub(crate) fn remap(base: &[u8], maps: &Maps) -> Vec<u8> {
    remap_within(base, maps, usize::MAX).unwrap_or_default()
}

/// [`remap`], empty where its walks take more steps than `base` has bytes, or give more code
/// offsets and places than a decode without a memory limit holds (32-bit targets: half of it;
/// as the decoder's, [`remap_from`]): the encoder's, which maps no such DEX.
pub(crate) fn remapped(base: &[u8], maps: &Maps) -> Vec<u8> {
    remap_steps(base, maps, isize::MAX.unsigned_abs() / 24, base.len() as u64).unwrap_or_default()
}

/// [`remap`], `None` where the class data give more than `most` code offsets and places: the
/// walks stop there.
#[cfg(test)]
fn remap_within(base: &[u8], maps: &Maps, most: usize) -> Option<Vec<u8>> {
    remap_steps(base, maps, most, u64::MAX)
}

/// [`remap_within`], `None` also where the walks would take more than `steps` steps: the fields
/// and methods each distinct class data item declares (as [`class_methods`] reads them), the entries of each
/// distinct type list and the code units of each distinct code item, counted before each is
/// walked. In a real DEX these are apart, two bytes a step at least: at most one a byte. Offsets
/// that overlap (a crafted DEX) were each walked from their own: a few-MB base with a filter-10
/// delta of a few bytes took minutes of time quadratic in it, whether the walks stored anything
/// or not, with a memory limit too (council round 16, Neon H1, Opus M1).
#[allow(clippy::disallowed_methods)] // one a class or an ID entry of the base (each 4 bytes of it at least), and a code offset and place a method walked: within `steps`, at most one a byte of the base
fn remap_steps(base: &[u8], maps: &Maps, most: usize, mut steps: u64) -> Option<Vec<u8>> {
    let mut out = base.to_vec();
    let Some(t) = Tables::read(base) else {
        return Some(out);
    };
    let by_space: [&[Option<u32>]; SPACES] = maps.0.each_ref().map(Vec::as_slice);
    let writes = &mut out[..base.len()];
    let mut put = |map: &[Option<u32>], off: usize, wide: bool| {
        if wide {
            put_index::<4>(base, writes, map, off);
        } else {
            put_index::<2>(base, writes, map, off);
        }
    };
    let [strings, types, protos, ..] = by_space;
    let mut lists = Vec::new();
    for i in 0..t.counts[TYPE] {
        put(strings, t.entry(TYPE, i), true);
    }
    for i in 0..t.counts[PROTO] {
        let e = t.entry(PROTO, i);
        put(strings, e, true);
        put(types, e + 4, true);
        lists.push(u32_at(base, e + 8).unwrap_or(0));
    }
    for i in 0..t.counts[FIELD] {
        let e = t.entry(FIELD, i);
        put(types, e, false);
        put(types, e + 2, false);
        put(strings, e + 4, true);
    }
    for i in 0..t.counts[METHOD] {
        let e = t.entry(METHOD, i);
        put(types, e, false);
        put(protos, e + 2, false);
        put(strings, e + 4, true);
    }
    let mut codes: Vec<u32> = Vec::new();
    // The class data's code offsets for the offset map: where each ULEB128 starts.
    let mut ulebs: Vec<u32> = Vec::new();
    let mut class_data: Vec<u32> = Vec::new();
    let offsets = &maps.1;
    for i in 0..t.classes {
        let e = t.classes_off + 32 * i;
        put(types, e, true);
        if u32_at(base, e + 8) != Some(NO_INDEX) {
            put(types, e + 8, true);
        }
        lists.push(u32_at(base, e + 12).unwrap_or(0));
        if u32_at(base, e + 16) != Some(NO_INDEX) {
            put(strings, e + 16, true);
        }
        if let Some(data) = u32_at(base, e + 24).filter(|&d| d != 0) {
            class_data.push(data);
        }
    }
    sort_dedup(&mut class_data);
    let mut over = false;
    for data in class_data.into_iter().filter_map(|d| usize::try_from(d).ok()) {
        let mut left = Some(steps);
        class_methods(base, data, &mut left, |_, code, pos, _| {
            if code != 0 && codes.len() + ulebs.len() >= most {
                over = true;
            } else if code != 0 {
                codes.push(code);
                if !offsets.0.is_empty() {
                    ulebs.extend(u32::try_from(pos).ok());
                }
            }
        });
        // Past `most`: stopped (council round 15: the walks went on); past `steps`, not walked.
        steps = left?;
        if over {
            return None;
        }
    }
    sort_dedup(&mut lists);
    for list in lists.into_iter().filter_map(|l| usize::try_from(l).ok()).filter(|&l| l != 0) {
        let n = at(base, list).unwrap_or(0);
        if list.saturating_add(4).saturating_add(n.saturating_mul(2)) <= base.len() {
            steps = steps.checked_sub(n as u64)?;
            for k in 0..n {
                put(types, list + 4 + 2 * k, false);
            }
        }
    }
    sort_dedup(&mut codes);
    // The tables by an opcode's operand bits: none, then each table.
    let by_operand: [&[Option<u32>]; 8] = [&[], strings, types, protos, by_space[FIELD], by_space[METHOD], &[], &[]];
    for &code in &codes {
        instructions(base, code as usize, &mut steps, |p, op| {
            put(by_operand[usize::from(op >> 3 & 7)], p + 2, op >= 64);
        })?;
    }
    if !offsets.0.is_empty() {
        offsets.move_tables(base, &mut out, &t, &codes, &ulebs);
    }
    Values { base, maps, out: &mut out }.walk();
    Some(out)
}

/// Whether the ID tables of `t` and `tn` (a base's and a new file's) are each within an eighth of
/// what a `Vec` holds, so that their keys (at most 12 bytes for 8 of a table, collected by
/// doubling), maps and runs are held (32-bit targets: 2^26 + 1 protos, 16 bytes each, doubled to
/// 2 GiB and panicked; council round 15, Opus L1, Neon L3). The remap's walks have their own
/// bound ([`remap_steps`]: an encoder maps no DEX past it; C23: the class data's half of this
/// check, which bounded them before, is part of it).
#[allow(clippy::needless_range_loop)] // two tables by space
fn tables_held(t: &Tables, tn: &Tables) -> bool {
    (0..SPACES).all(|k| t.counts[k].max(tn.counts[k]) <= isize::MAX.unsigned_abs() / 8 / ENTRY[k])
}

/// Rewrites the `N`-byte index at `off` in `out`, as `base` holds it, by `map` where the new
/// index fits in `N` bytes.
fn put_index<const N: usize>(base: &[u8], out: &mut [u8], map: &[Option<u32>], off: usize) {
    let (Some(old), Some(new_at)) = (base.get(off..off + N), out.get_mut(off..off + N)) else {
        return;
    };
    let old = old.iter().rev().fold(0, |v, &b| v << 8 | u32::from(b));
    if let Some(&Some(new)) = map.get(old as usize)
        && (N == 4 || new <= 0xffff)
    {
        new_at.copy_from_slice(&new.to_le_bytes()[..N]);
    }
}

/// Sorts and deduplicates `keys`.
#[inline(never)]
fn sort_dedup(keys: &mut Vec<u32>) {
    sort(keys);
    keys.dedup();
}

/// Sorts `keys` (a radix sort, at most 12 bits at a time from the lowest, in as few passes as the
/// largest key needs: items' offsets come in no order the library's sorts gain from).
#[inline(never)]
#[allow(clippy::disallowed_methods)] // a copy of the keys held
fn sort(keys: &mut Vec<u32>) {
    let bits = 32 - keys.iter().fold(0, |m, &k| m | k).leading_zeros();
    if bits == 0 {
        return;
    }
    let width = bits.div_ceil(bits.div_ceil(12));
    let mut sorted = vec![0u32; keys.len()];
    let mask = ((1 << width) - 1) & 0xfff;
    for shift in (0..bits).step_by(width as usize) {
        let mut starts = [0u32; 0x1000];
        for &k in keys.iter() {
            starts[(k >> shift & mask) as usize] += 1;
        }
        let mut sum = 0;
        for start in &mut starts[..=mask as usize] {
            (*start, sum) = (sum, sum + *start);
        }
        for &k in keys.iter() {
            let digit = (k >> shift & mask) as usize;
            sorted[starts[digit] as usize] = k;
            starts[digit] += 1;
        }
        core::mem::swap(keys, &mut sorted);
    }
}

/// Encoded values nest at most this deep (arrays and annotations in values).
const VALUE_DEPTH: usize = 8;

/// The references of the base's annotations, encoded arrays (static values, call sites),
/// annotation directories and method handles, rewritten into `out` as [`remap`] does: an
/// encoded value where the new index has the same least width, a ULEB128 where it has the same
/// length, a fixed field where it fits. Kotlin puts an annotation of strings into every class,
/// so one string added renumbers most of them (tasks −10%, libre −3%, email −10% at level 3).
/// The sections are found in the map list (offset at 0x34); a malformed item ends its section.
struct Values<'a> {
    base: &'a [u8],
    maps: &'a Maps,
    out: &'a mut [u8],
}

impl Values<'_> {
    fn walk(&mut self) {
        let base = self.base;
        let Some(list) = at(base, 0x34) else { return };
        let Some(n) = at(base, list) else { return };
        for k in 0..n.min(64) {
            let e = list + 4 + 12 * k;
            let (Some(kind), Some(count), Some(off)) = (u16_at(base, e), at(base, e + 4), at(base, e + 8)) else {
                return;
            };
            if off > base.len() {
                continue;
            }
            let mut p = off;
            for _ in 0..count {
                let next = match kind {
                    0x0008 => {
                        let space = if u16_at(base, p).is_some_and(|t| t <= 3) { FIELD } else { METHOD };
                        self.put(space, p + 4, 2, false);
                        Some(p + 8)
                    }
                    0x2004 => self.annotation(p + 1, 0),
                    0x2005 => self.array(p, 0),
                    0x2006 => self.directory((p + 3) & !3),
                    0x1002 | 0x1003 if !self.maps.1.0.is_empty() => self.offsets((p + 3) & !3),
                    _ => None,
                };
                let Some(next) = next.filter(|&q| q <= base.len()) else { break };
                p = next;
            }
        }
    }

    /// The `width`-byte little-endian index of `space` at `off`; of its least width if `least`
    /// (as encoded values hold them).
    fn put(&mut self, space: usize, off: usize, width: usize, least: bool) {
        let Some(old) = self.base.get(off..off + width) else { return };
        let old = old.iter().rev().fold(0u32, |v, &b| v << 8 | u32::from(b));
        let fits = |n: u32| {
            let need = n.max(1).ilog2() as usize / 8 + 1;
            if least { need == width } else { need <= width }
        };
        if let Some(new) = self.maps.get(space, old).filter(|&n| fits(n)) {
            self.out[off..off + width].copy_from_slice(&new.to_le_bytes()[..width]);
        }
    }

    /// The ULEB index of `space` at `off`, ending at `end`.
    fn put_uleb(&mut self, space: usize, off: usize, end: usize, old: u32) {
        if let Some(new) = self.maps.get(space, old) {
            uleb_into(&mut self.out[off..end], new);
        }
    }

    /// The offset list (annotation set or set list) at `p`: u32 count, then u32 offsets; where
    /// it ends.
    fn offsets(&mut self, p: usize) -> Option<usize> {
        let end = at(self.base, p)?.checked_mul(4)?.checked_add(p + 4).filter(|&e| e <= self.base.len())?;
        for q in (p + 4..end).step_by(4) {
            self.maps.1.put(self.base, self.out, q);
        }
        Some(end)
    }

    /// The encoded value at `p`; where it ends.
    fn value(&mut self, p: usize, depth: usize) -> Option<usize> {
        let header = *self.base.get(p)?;
        let (width, kind) = (usize::from(header >> 5) + 1, header & 0x1f);
        let space = match kind {
            0x1c if depth < VALUE_DEPTH => return self.array(p + 1, depth + 1),
            0x1d if depth < VALUE_DEPTH => return self.annotation(p + 1, depth + 1),
            0x1e | 0x1f => return Some(p + 1),
            0x15 => Some(PROTO),
            0x17 => Some(STRING),
            0x18 => Some(TYPE),
            0x19 | 0x1b => Some(FIELD),
            0x1a => Some(METHOD),
            0x00 | 0x02..=0x04 | 0x06 | 0x10 | 0x11 | 0x16 => None,
            _ => return None,
        };
        if let Some(space) = space.filter(|_| width <= 4) {
            self.put(space, p + 1, width, true);
        }
        Some(p + 1 + width)
    }

    /// The encoded array at `p`; where it ends.
    fn array(&mut self, p: usize, depth: usize) -> Option<usize> {
        let (size, mut q) = uleb(self.base, p)?;
        for _ in 0..size {
            q = self.value(q, depth)?;
        }
        Some(q)
    }

    /// The encoded annotation at `p`; where it ends.
    fn annotation(&mut self, p: usize, depth: usize) -> Option<usize> {
        let (kind, q) = uleb(self.base, p)?;
        self.put_uleb(TYPE, p, q, kind);
        let (size, mut q) = uleb(self.base, q)?;
        for _ in 0..size {
            let (name, r) = uleb(self.base, q)?;
            self.put_uleb(STRING, q, r, name);
            q = self.value(r, depth)?;
        }
        Some(q)
    }

    /// The annotations directory at `p`: its field and method indices; where it ends.
    fn directory(&mut self, p: usize) -> Option<usize> {
        let counts = [at(self.base, p + 4)?, at(self.base, p + 8)?, at(self.base, p + 12)?];
        self.maps.1.put(self.base, self.out, p);
        let mut q = p + 16;
        for (k, &n) in counts.iter().enumerate() {
            let space = if k == 0 { FIELD } else { METHOD };
            for _ in 0..n {
                if q + 8 > self.base.len() {
                    return None;
                }
                self.put(space, q, 4, false);
                self.maps.1.put(self.base, self.out, q + 4);
                q += 8;
            }
        }
        Some(q)
    }
}

/// Calls `f` with the method index, the code offset and where the code offset's ULEB128 starts
/// and ends, for each method of the class data at `off`, its fields and methods (the steps of the
/// walk at most) taken from `left` first: none walked where they are more (`left` then `None`;
/// council round 16, Neon H1: walks were bounded on neither side).
fn class_methods(data: &[u8], off: usize, left: &mut Option<u64>, mut f: impl FnMut(u32, u32, usize, usize)) -> Option<()> {
    let mut i = off;
    let mut counts = [0u32; 4];
    for c in &mut counts {
        (*c, i) = uleb(data, i)?;
    }
    *left = left.and_then(|l| l.checked_sub(counts.iter().map(|&c| u64::from(c)).sum()));
    left.as_ref()?;
    // Static and instance fields (index step, flags), then direct and virtual methods (index
    // step, flags, code offset).
    for (list, n) in counts.into_iter().enumerate() {
        let mut index = 0u32;
        for _ in 0..n {
            let step;
            (step, i) = uleb(data, i)?;
            index = index.wrapping_add(step);
            (_, i) = uleb(data, i)?;
            if list >= 2 {
                let (code, end) = uleb(data, i)?;
                f(index, code, i, end);
                i = end;
            }
        }
    }
    Some(())
}

/// Writes `value` as a ULEB128 over `out` if it takes exactly as many bytes.
fn uleb_into(out: &mut [u8], mut value: u32) {
    if value.max(1).ilog2() as usize / 7 + 1 != out.len() {
        return;
    }
    for b in out {
        *b = u8::try_from(value & 0x7f).unwrap_or(0) | if value >= 0x80 { 0x80 } else { 0 };
        value >>= 7;
    }
}

/// Calls `f` with the position and [`OPCODES`] entry of each instruction of the code item at
/// `off` that has an index operand, skipping payloads; its code units taken from `steps` first,
/// `None` where they are fewer.
fn instructions(data: &[u8], off: usize, steps: &mut u64, mut f: impl FnMut(usize, u8)) -> Option<()> {
    if off > data.len() {
        return Some(());
    }
    let Some(units) = at(data, off + 12) else {
        return Some(());
    };
    let start = off + 16;
    let Some(end) = units
        .checked_mul(2)
        .and_then(|n| start.checked_add(n))
        .filter(|&end| end <= data.len())
    else {
        return Some(());
    };
    *steps = steps.checked_sub(units as u64)?;
    let code = &data[..end];
    let mut p = start;
    while p < code.len() - 1 {
        let info = OPCODES[usize::from(code[p])];
        if info >= 0x80 {
            if (1..=3).contains(&code[p + 1]) {
                p = p.saturating_add(payload_units(data, p).unwrap_or(usize::MAX / 4).saturating_mul(2));
                continue;
            }
        } else if info >= 8 {
            f(p, info);
        }
        p += 2 * usize::from(info & 7);
    }
    Some(())
}

/// Code units of the switch or array payload at `p`.
fn payload_units(data: &[u8], p: usize) -> Option<usize> {
    let size = usize::try_from(u16_at(data, p + 2)?).ok()?;
    Some(match data[p + 1] {
        1 => size * 2 + 4,
        2 => size * 4 + 2,
        _ => {
            let count = at(data, p + 4)?;
            count.checked_mul(size)?.div_ceil(2).checked_add(4)?
        }
    })
}

/// A DEX of its header, `classes` class definitions whose class data start a byte apart in a
/// run of 0x7f bytes, each declaring 127 of every list: every walk finds 254 code offsets.
#[cfg(test)]
pub(crate) fn overlapping_class_data(classes: usize) -> Vec<u8> {
    let data_at = 0x80 + 32 * classes;
    let mut d = vec![0x7fu8; data_at + classes + 4096];
    d[..data_at].fill(0);
    d[..8].copy_from_slice(b"dex\n035\0");
    d[0x60..0x64].copy_from_slice(&u32::try_from(classes).unwrap_or(0).to_le_bytes());
    d[0x64..0x68].copy_from_slice(&0x80u32.to_le_bytes());
    for i in 0..classes {
        let at = u32::try_from(data_at + i).unwrap_or(0);
        d[0x80 + 32 * i + 24..0x80 + 32 * i + 28].copy_from_slice(&at.to_le_bytes());
    }
    d
}

/// Maps that rename nothing (no tables, no offsets).
#[cfg(test)]
pub(crate) fn no_maps() -> Maps {
    Maps(Default::default(), Offsets::default())
}

#[cfg(test)]
mod tests {
    /// A DEX base whose 1 GiB string table gives maps and keys past what a `Vec` holds (8 bytes
    /// an entry of 4) is refused: too large to decode, no maps to encode (32-bit targets: they
    /// panicked with "capacity overflow"; council round 14 sweep). 1 GiB of address space: run
    /// alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1 GiB of address space: run alone"]
    fn string_tables_past_what_a_vec_holds_are_refused() {
        let mut d = alloc::vec![0u8; 0x70 + (1 << 30)];
        d[..8].copy_from_slice(b"dex\n035\0");
        d[0x38..0x40].copy_from_slice(&[0, 0, 0, 0x10, 0x70, 0, 0, 0]);
        let t = Tables::read(&d).expect("tables");
        assert!(Keys::read(&d, &t).is_none());
        assert!(matches!(read_maps_with(&[0, 0, 0, 0, 0], &t), Err(Error::TooLarge)));
    }

    use super::*;

    /// The references of annotations, encoded arrays, annotation directories and method
    /// handles follow the maps where the new index keeps their width; the rest stays.
    #[test]
    fn values_are_remapped_where_they_keep_their_width() {
        let mut d = vec![0u8; 0x200];
        d[..8].copy_from_slice(b"dex\n035\0");
        // An annotation (type 5): name 7 = string 0x10; name 200 = [type 3, method 0x1234];
        // name 0x7f = string 0x7f.
        let annotation = [1, 5, 3, 7, 0x17, 0x10, 0xc8, 0x01, 0x1c, 2, 0x18, 3, 0x3a, 0x34, 0x12, 0x7f, 0x17, 0x7f];
        d[0x100..0x100 + annotation.len()].copy_from_slice(&annotation);
        // An encoded array: field 9, then the enum field 4.
        d[0x140..0x145].copy_from_slice(&[2, 0x19, 9, 0x1b, 4]);
        // An annotations directory: one field (4) and one method (0x1234).
        for (k, v) in [0u32, 1, 1, 0, 4, 0x180, 0x1234, 0x180].iter().enumerate() {
            d[0x160 + 4 * k..0x164 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        // A method handle putting static field 9.
        d[0x190..0x198].copy_from_slice(&[0, 0, 0, 0, 9, 0, 0, 0]);
        d[0x34..0x38].copy_from_slice(&0x1a0u32.to_le_bytes());
        d[0x1a0] = 4;
        for (k, (kind, at)) in [(0x2004u16, 0x100u32), (0x2005, 0x140), (0x2006, 0x15e), (0x0008, 0x190)].iter().enumerate() {
            let e = 0x1a4 + 12 * k;
            d[e..e + 2].copy_from_slice(&kind.to_le_bytes());
            d[e + 4] = 1;
            d[e + 8..e + 12].copy_from_slice(&at.to_le_bytes());
        }
        let shift = |n: u32, f: fn(u32) -> u32| (0..n).map(|i| Some(f(i))).collect::<Vec<_>>();
        let maps = Maps([
            shift(300, |i| i + 1),
            shift(10, |i| if i == 3 { 300 } else { i + 1 }),
            Vec::new(),
            shift(10, |i| if i == 4 { 70_000 } else { i + 1 }),
            shift(0x1300, |i| if i == 0x1234 { 0x12ff } else { i }),
        ], Offsets::default());
        let out = remap(&d, &maps);
        let changed = [1, 6, 3, 8, 0x17, 0x11, 0xc9, 0x01, 0x1c, 2, 0x18, 3, 0x3a, 0xff, 0x12, 0x7f, 0x17, 0x80];
        assert_eq!(out[0x100..0x100 + annotation.len()], changed);
        assert_eq!(out[0x140..0x145], [2, 0x19, 10, 0x1b, 4]);
        assert_eq!(out[0x170..0x174], 70_000u32.to_le_bytes());
        assert_eq!(out[0x178..0x17c], 0x12ffu32.to_le_bytes());
        assert_eq!(out[0x194], 10);
    }

    /// The radix sort sorts as the library does, at every key width; the offset map's cursor
    /// finds the run a plain search finds, in any order of lookups, also past runs that start
    /// together.
    #[test]
    fn sort_and_offsets_agree_with_plain_searches() {
        let mut x = 0x2545_f491_u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for bits in [0, 1, 7, 12, 13, 23, 24, 25, 32] {
            let mut keys: Vec<u32> = (0..3000).map(|_| next().checked_shr(32 - bits).unwrap_or(0)).collect();
            let mut expected = keys.clone();
            expected.sort_unstable();
            sort(&mut keys);
            assert_eq!(keys, expected, "{bits}");
        }
        let mut runs: Vec<(u32, u32)> = (0..200).map(|_| (next() % 100_000, next())).collect();
        runs.sort_unstable_by_key(|r| r.0);
        runs.push((runs[150].0, 7));
        runs.sort_by_key(|r| r.0);
        let offsets = Offsets(runs.clone(), Cell::new(0));
        let mut queries: Vec<u32> = (0..2000).map(|_| next() % 110_000).collect();
        queries.extend((0..2000).map(|k| k * 55));
        queries.extend(runs.iter().map(|r| r.0));
        for off in queries {
            let k = runs.partition_point(|r| r.0 <= off);
            let expected = if k == 0 { off } else { off.wrapping_add(runs[k - 1].1) };
            assert_eq!(offsets.get(off), expected, "{off}");
        }
    }

    /// The offset map moves string data, class definition, class data, code item and
    /// annotation offsets by the run they fall in; 0 and same-length-only ULEB128s stay; the
    /// map is read back as written, and bad maps are refused.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn offsets_move_by_their_run() {
        let mut d = vec![0u8; 0x300];
        d[..8].copy_from_slice(b"dex\n035\0");
        let put = |d: &mut Vec<u8>, at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        // Two strings (data at 0x90 and 0x1f0), one class.
        for (at, v) in [(0x38, 2), (0x3c, 0x70), (0x70, 0x90), (0x74, 0x1f0), (0x60, 1), (0x64, 0x78)] {
            put(&mut d, at, v);
        }
        // The class: interfaces 0 (none), annotations directory 0x200, class data 0x100.
        for (f, v) in [(12, 0), (20, 0x200), (24, 0x100), (28, 0)] {
            put(&mut d, 0x78 + f, v);
        }
        // Class data: two direct methods, code at 0x180 and at 0x3ffe (whose new offset would
        // need 3 bytes).
        d[0x100..0x10c].copy_from_slice(&[0, 0, 2, 0, 0, 1, 0x80, 0x03, 1, 1, 0xfe, 0x7f]);
        put(&mut d, 0x180 + 8, 0x1f8);
        // Annotations directory: class annotations 0x240 (a set of one annotation, 0x250).
        put(&mut d, 0x200, 0x240);
        put(&mut d, 0x240, 1);
        put(&mut d, 0x244, 0x250);
        put(&mut d, 0x34, 0x2a0);
        put(&mut d, 0x2a0, 2);
        for (k, (kind, at)) in [(0x2006u32, 0x200u32), (0x1003, 0x240)].iter().enumerate() {
            put(&mut d, 0x2a4 + 12 * k, *kind);
            put(&mut d, 0x2a8 + 12 * k, 1);
            put(&mut d, 0x2ac + 12 * k, *at);
        }
        let ids = [vec![Some(0), Some(1)], Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let runs = vec![(0x80, 0x100), (0x1f0, 0u32.wrapping_sub(4)), (0x3000, 0x10)];
        let mut table = Vec::new();
        write_maps(&Maps(ids.clone(), Offsets::default()), &mut table);
        table.pop();
        let ids_only = table.len();
        let maps = Maps(ids, Offsets(runs, Cell::new(0)));
        table.clear();
        write_maps(&maps, &mut table);
        let read = read_maps(&table, &d).unwrap();
        assert_eq!(read.1.0, maps.1.0);
        let out = remap(&d, &read);
        let u32s = |at: usize| u32_at(&out, at).unwrap();
        assert_eq!([u32s(0x70), u32s(0x74)], [0x190, 0x1ec]);
        assert_eq!([u32s(0x78 + 12), u32s(0x78 + 20), u32s(0x78 + 24)], [0, 0x1fc, 0x200]);
        assert_eq!(out[0x106..0x108], [0x80, 0x05]);
        assert_eq!(out[0x10a..0x10c], [0xfe, 0x7f]);
        assert_eq!(u32s(0x180 + 8), 0x1f4);
        assert_eq!([u32s(0x200), u32s(0x244)], [0x23c, 0x24c]);
        // A gap and a shift difference beyond 32 bits, a start past 2^32, bytes left over.
        let wide = [0x80, 0x80, 0x80, 0x80, 0x10];
        let bad = [[&[1][..], &wide, &[0]].concat(), [&[1, 0][..], &wide].concat(), vec![2, 0xff, 0xff, 0xff, 0xff, 0x0f, 0, 1, 0], vec![0, 0]];
        for bad in bad {
            let mut t = table[..ids_only].to_vec();
            t.extend_from_slice(&bad);
            assert!(read_maps(&t, &d).is_err());
        }
    }

    /// Release review 1 SF-4: map-list and class-data offsets near `u32::MAX` must be treated as
    /// out-of-bounds identically on 32-bit and 64-bit targets, never wrapping into `out[0..]`.
    /// Class data that overlap are each walked from their own offset: with a limit on the code
    /// offsets they give, more is too large (`None`), the output otherwise the same.
    #[test]
    fn remap_within_bounds_overlapping_class_data() {
        // 64 class definitions whose class data start a byte apart in a run of 0x7f bytes, each
        // declaring 127 of every list: every walk finds 254 code offsets.
        let (classes, data_at) = (64usize, 0x880u32);
        let mut d = vec![0x7fu8; 0x880 + 4096];
        d[..0x880].fill(0);
        d[..8].copy_from_slice(b"dex\n035\0");
        d[0x60..0x64].copy_from_slice(&64u32.to_le_bytes());
        d[0x64..0x68].copy_from_slice(&0x80u32.to_le_bytes());
        for (i, at) in (data_at..data_at + 64).enumerate() {
            d[0x80 + 32 * i + 24..0x80 + 32 * i + 28].copy_from_slice(&at.to_le_bytes());
        }
        let maps = Maps(Default::default(), Offsets::default());
        assert_eq!(remap_within(&d, &maps, usize::MAX), Some(remap(&d, &maps)));
        assert_eq!(remap_within(&d, &maps, classes * 254).as_deref(), Some(&remap(&d, &maps)[..]));
        assert_eq!(remap_within(&d, &maps, classes * 254 - 1), None);
    }

    #[test]
    fn remap_ignores_near_u32_max_offsets_without_wrapping() {
        let mut d = vec![0u8; 0x300];
        d[..8].copy_from_slice(b"dex\n035\0");
        let put = |d: &mut [u8], at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        // One class_def whose class_data_off holds a method with code_off = 0xffff_fff8
        // (would wrap code_off + 8 to 0 in move_tables and code_off + 12 to 4 in instructions on i686).
        put(&mut d, 0x60, 1);
        put(&mut d, 0x64, 0x80);
        put(&mut d, 0x80 + 24, 0x100);
        d[0x100..0x10a].copy_from_slice(&[0, 0, 1, 0, 0, 0, 0xf8, 0xff, 0xff, 0xff]);
        d[0x10a] = 0x0f; // ULEB128 for 0xffff_fff8
        // Map list at 0x200 with near-u32::MAX offsets for 0x2006 (directory), 0x1003 (offsets),
        // and 0x0008 (method handle).
        put(&mut d, 0x34, 0x200);
        put(&mut d, 0x200, 3);
        for (k, (kind, off)) in [(0x2006u32, 0xffff_fffdu32), (0x1003, 0xffff_fffd), (0x0008, 0xffff_fffc)].iter().enumerate() {
            put(&mut d, 0x204 + 12 * k, *kind);
            put(&mut d, 0x208 + 12 * k, 1);
            put(&mut d, 0x20c + 12 * k, *off);
        }
        let ids = [vec![Some(1)], vec![Some(1)], vec![Some(1)], vec![Some(1)], vec![Some(1)]];
        let maps = Maps(ids, Offsets(vec![(0, 0x1234)], Cell::new(0)));
        let out = remap(&d, &maps);
        assert_eq!(&out[..16], &d[..16], "header bytes must not be clobbered by wrapping offsets");
    }

    /// A DEX declaring 2^26 + 1 protos (805 MB of its table, zero bytes): their keys (16 bytes
    /// each on 32-bit targets, doubled: 2 GiB) cannot be held, so it has no maps (it panicked
    /// with "capacity overflow"; council round 15, Opus L1, Neon L3). Address space for the file,
    /// 1 GiB written before the fix: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "0.8 GB of address space, 1 GiB written before the fix: run alone"]
    fn id_tables_past_what_a_vec_holds_have_no_maps() {
        let count = (1usize << 26) + 1;
        let mut base = vec![0u8; 0x70 + 12 * count];
        base[..8].copy_from_slice(b"dex\n035\0");
        base[0x48..0x4c].copy_from_slice(&u32::try_from(count).expect("a count").to_le_bytes());
        base[0x4c..0x50].copy_from_slice(&0x70u32.to_le_bytes());
        let mut new = vec![0u8; 0x70];
        new[..8].copy_from_slice(b"dex\n035\0");
        assert!(maps(&base, &new).is_none());
    }

    /// 2^20 + 2^14 class definitions a byte apart into a run of 0x7f bytes (34 MB), each walk
    /// finding 254 code offsets: past 2^28 offsets the encoder's remap declines on 32-bit
    /// targets (4 bytes an offset, doubled: 2 GiB, it panicked with "capacity overflow"), and
    /// on 64-bit within a bound proportional to the file (council round 15, Opus M1, Sol M3).
    /// 1 GiB written before the fix: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "34 MB, 1 GiB written before the fix: run alone"]
    fn remap_of_overlapping_class_data_past_what_a_vec_holds_declines() {
        let d = overlapping_class_data((1 << 20) + (1 << 14));
        let mut new = d.clone();
        *new.last_mut().expect("bytes") ^= 1;
        assert!(maps(&d, &new).is_none_or(|m| remapped(&d, &m).is_empty()));
    }

    /// DEX files whose class data the remap walks past its bound have no maps' remap, whether
    /// the walks find code offsets or not (walks of fields only find none and took time quadratic
    /// in the file; council round 15, Opus M1, Sol M3); the decoder's walks stop at their
    /// offsets' bound, as before. (C23: the bound is the remap's own, [`remap_steps`].)
    #[test]
    fn class_data_walked_past_the_remaps_bound_have_no_maps() {
        let d = overlapping_class_data(64);
        assert!(remapped(&d, &no_maps()).is_empty() && remap_within(&d, &no_maps(), usize::MAX).is_some());
        let mut new = d.clone();
        *new.last_mut().expect("bytes") ^= 1;
        assert!(maps(&d, &new).is_none_or(|m| remapped(&d, &m).is_empty()));
        // Fields only: counts of 16,383 fields (2 bytes each), in a run shorter than their list.
        let mut d = overlapping_class_data(4096);
        for (k, b) in d[0x80 + 32 * 4096..].iter_mut().enumerate() {
            *b = if k % 2 == 0 { 0xff } else { 0x7f };
        }
        assert!(remapped(&d, &no_maps()).is_empty() && remap_within(&d, &no_maps(), 0).is_some());
        // Disjoint class data, as a real DEX's: within it.
        let d = overlapping_class_data(1);
        assert_eq!(remapped(&d, &no_maps()), remap(&d, &no_maps()));
    }

    /// A DEX as the decode fuzz target's base: `n` strings, types, fields and methods ("nameNN",
    /// class and name `i`), one proto (no parameters) and `classes` class definitions of type 0,
    /// with no class data or annotations; where the class definitions start.
    fn small_dex(n: usize, classes: usize) -> (Vec<u8>, usize) {
        let (str_off, type_off) = (0x70, 0x70 + 4 * n);
        let (proto_off, field_off) = (type_off + 4 * n, type_off + 4 * n + 12);
        let (method_off, class_off) = (field_off + 8 * n, field_off + 16 * n);
        let mut d = vec![0u8; class_off + 32 * classes];
        d[..8].copy_from_slice(b"dex\n035\0");
        let tables = [(n, str_off), (n, type_off), (1, proto_off), (n, field_off), (n, method_off), (classes, class_off)];
        for (k, (count, off)) in tables.into_iter().enumerate() {
            put(&mut d, 0x38 + 8 * k, count);
            put(&mut d, 0x3c + 8 * k, off);
        }
        for i in 0..n {
            let at = d.len();
            put(&mut d, str_off + 4 * i, at);
            d.extend_from_slice(format!("\x06name{i:02}\0").as_bytes());
            put(&mut d, type_off + 4 * i, i);
            let index = u16::try_from(i).expect("an index").to_le_bytes();
            d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&index);
            put(&mut d, field_off + 8 * i + 4, i);
            d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&index);
            put(&mut d, method_off + 8 * i + 4, i);
        }
        d.resize(d.len().next_multiple_of(4), 0);
        (d, class_off)
    }

    fn put(d: &mut [u8], at: usize, v: usize) {
        d[at..at + 4].copy_from_slice(&u32::try_from(v).expect("a u32").to_le_bytes());
    }

    /// An annotation directory whose `k` parameter annotations all name one list of `k` sets,
    /// each the same set of `k` entries: walked once per entry, it took k^3 steps (k = 2,000 in
    /// 50 KB: 8 * 10^9 pairs, 96 GiB on 64-bit targets; C20 sweep N5, C21 Neon B3). Past a step
    /// a byte of the two files there are no maps; a few such lists have them.
    #[test]
    fn annotation_lists_walked_past_a_step_a_byte_have_no_maps() {
        for (k, mapped) in [(3, true), (160, false)] {
            let (mut d, class_off) = small_dex(40, 1);
            let set = d.len();
            d.extend_from_slice(&u32::try_from(k).expect("a count").to_le_bytes());
            for _ in 0..k {
                d.extend_from_slice(&u32::try_from(set).expect("an offset").to_le_bytes());
            }
            let list = d.len();
            d.extend_from_within(set..list);
            let dir = d.len();
            d.extend_from_slice(&[0; 12]);
            d.extend_from_slice(&u32::try_from(k).expect("a count").to_le_bytes());
            for i in 0..k {
                d.extend_from_slice(&u32::try_from(i % 40).expect("an index").to_le_bytes());
                d.extend_from_slice(&u32::try_from(list).expect("an offset").to_le_bytes());
            }
            put(&mut d, class_off + 20, dir);
            let mut new = d.clone();
            new.extend_from_slice(&[0; 4]);
            assert_eq!(maps(&d, &new).is_some(), mapped, "{k}");
        }
    }

    /// 1,000 base classes of one type, each with its own (empty) class data, against a new class
    /// with 20,000 methods: the new class data was walked for each, quadratic in the files (C20
    /// sweep N5). Past a step a byte of the two files there are no maps; one base class has them.
    #[test]
    fn class_data_walked_past_a_step_a_byte_have_no_maps() {
        for (classes, mapped) in [(1, true), (1000, false)] {
            let (mut base, class_off) = small_dex(40, classes);
            let empty = base.len();
            base.extend_from_slice(&[0; 1004]);
            for c in 0..classes {
                put(&mut base, class_off + 32 * c + 24, empty + c);
            }
            let (mut new, class_off) = small_dex(40, 1);
            let data = new.len();
            put(&mut new, class_off + 24, data);
            new.extend_from_slice(&[0, 0, 0xa0, 0x9c, 0x01, 0]);
            for _ in 0..20_000 {
                new.extend_from_slice(&[1, 1, 0]);
            }
            assert_eq!(maps(&base, &new).is_some(), mapped, "{classes}");
        }
    }

    /// Class data counts near 2^64 do not wrap the remap's bound: counts of `u32::MAX` (the most a
    /// count is read as, as `class_methods` reads it) sum in 64 bits past it, and counts past
    /// 32 bits are not read at all, so nothing is walked (four of 2^62 summed to 0 without overflow
    /// checks, and panicked with them; C21, Sol A; C23: the counts as the walk reads them).
    #[test]
    fn class_data_counts_near_2_64_do_not_wrap_the_remaps_bound() {
        for (count, refused) in [(u64::from(u32::MAX), true), (1 << 62, false)] {
            let (mut d, class_off) = small_dex(40, 1);
            let data = d.len();
            put(&mut d, class_off + 24, data);
            for _ in 0..4 {
                write_varint(&mut d, count);
            }
            assert_eq!(remapped(&d, &no_maps()).is_empty(), refused, "{count}");
        }
    }

    /// A DEX whose remap walks overlap, `n` of them each about `long` steps, in one of three
    /// shapes: class data of fields only (no code offset stored), type lists of protos, code items
    /// of methods; each start 4 bytes (a class data item: a byte) after the one before.
    fn overlapping_walks(shape: usize, n: usize, long: usize) -> Vec<u8> {
        let long = u32::try_from(long).expect("a count");
        match shape {
            0 => {
                // Counts of 16,383 fields (2 bytes each) in a run shorter than their lists.
                let mut d = overlapping_class_data(n);
                for (k, b) in d[0x80 + 32 * n..].iter_mut().enumerate() {
                    *b = if k % 2 == 0 { 0xff } else { 0x7f };
                }
                d
            }
            1 => {
                let region = 0x70 + 12 * n;
                let mut d = vec![0u8; region + 4 * n + 4 + 2 * long as usize];
                d[..8].copy_from_slice(b"dex\n035\0");
                put(&mut d, 0x48, n);
                put(&mut d, 0x4c, 0x70);
                for i in 0..n {
                    put(&mut d, 0x70 + 12 * i + 8, region + 4 * i);
                }
                for at in (region..d.len() - 3).step_by(4) {
                    put(&mut d, at, long as usize);
                }
                d
            }
            _ => {
                let mut d = vec![0u8; 0x90];
                d[..8].copy_from_slice(b"dex\n035\0");
                put(&mut d, 0x60, 1);
                put(&mut d, 0x64, 0x70);
                put(&mut d, 0x70 + 24, 0x90);
                let code = 0x90 + 4 + 8 * n;
                d.extend_from_slice(&[0, 0]);
                write_varint(&mut d, n as u64);
                d.push(0);
                for i in 0..n {
                    d.extend_from_slice(&[u8::from(i > 0), 1]);
                    // The code offset in 5 bytes (a ULEB128 not minimal).
                    let v = code + 4 * i;
                    d.extend((0..5).map(|k| u8::try_from(v >> (7 * k) & 0x7f).expect("7 bits") | if k < 4 { 0x80 } else { 0 }));
                }
                d.resize(code, 0);
                d.resize(code + 4 * n + 16 + 2 * long as usize, 0);
                for at in (code..d.len() - 3).step_by(4) {
                    put(&mut d, at, long as usize);
                }
                d
            }
        }
    }

    /// The remap's walks take at most a step a byte of the base, counted before each walk, on
    /// both sides: overlapping walks of class data (fields only: no code offset stored), type
    /// lists and code items are refused by the decoder (too large: they took time quadratic in
    /// the base, a few-MB base with a filter-10 delta of a few bytes minutes, a memory limit
    /// too) and give no maps' remap in the encoder; the same shapes apart are remapped alike
    /// (council round 16, Neon H1, Opus M1; the type lists and code items found in C23).
    #[test]
    fn remap_walks_past_a_step_a_byte_are_refused() {
        // Maps that rename nothing, as long as the tables, and their bytes.
        let maps = |d: &[u8]| {
            let t = Tables::read(d).expect("tables");
            let maps = Maps(core::array::from_fn(|k| vec![None; t.counts[k]]), Offsets::default());
            let mut table = Vec::new();
            write_maps(&maps, &mut table);
            (maps, table)
        };
        for shape in 0..3 {
            let d = overlapping_walks(shape, 1024, 2048);
            let (m, table) = maps(&d);
            assert_eq!(remapped(&d, &m), [], "shape {shape}");
            assert_eq!(remap_from(&table, &d, crate::Lim::none(usize::MAX)), Err(Error::TooLarge), "shape {shape}");
            // Within the bound: as without it.
            let d = if shape == 0 { overlapping_class_data(1) } else { overlapping_walks(shape, 16, 8) };
            let (m, table) = maps(&d);
            assert_eq!(remapped(&d, &m), remap(&d, &m), "shape {shape}");
            assert_eq!(remap_from(&table, &d, crate::Lim::none(usize::MAX)).as_deref(), Ok(&remap(&d, &m)[..]), "shape {shape}");
        }
    }

    /// Base classes sharing one class data item of `m` methods (all method 0, with code), each
    /// matched to a new class of its own with that one method: the base's methods were paired
    /// again for each class without a step taken (`m * classes` pairs, two offsets found each:
    /// a 1.1 MB pair asked for 16 GB; council round 17, Neon H1). Past a step a byte of the two
    /// files there are no maps; two classes have them.
    #[test]
    fn base_methods_paired_again_take_their_steps() {
        for (classes, m, mapped) in [(2usize, 3u64, true), (200, 2000, false)] {
            let (mut base, class_off) = small_dex(40, classes);
            let (mut new, new_off) = small_dex(40, classes);
            let shared = base.len();
            base.extend_from_slice(&[0, 0]);
            write_varint(&mut base, m);
            base.push(0);
            for _ in 0..m {
                base.extend_from_slice(&[0, 1, 0x70]);
            }
            for c in 0..classes {
                put(&mut base, class_off + 32 * c, c);
                put(&mut base, class_off + 32 * c + 24, shared);
                put(&mut new, new_off + 32 * c, c);
                let own = new.len();
                new.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0x70]);
                put(&mut new, new_off + 32 * c + 24, own);
            }
            assert_eq!(maps(&base, &new).is_some(), mapped, "{classes} classes of {m} methods");
        }
    }

    /// String IDs repeating one offset take their string's bytes each from the scan's budget,
    /// as distinct ones do: compared in the maps once an ID, `n` IDs of one `n`-byte string cost
    /// n^2 (a 2.5 MB pair 20 s; council round 17, Neon M2, Opus2 M2). Past 4 bytes a byte of the
    /// file there are no maps; a few such IDs have them.
    #[test]
    fn repeated_string_ids_take_their_bytes_from_the_budget() {
        for (ids, mapped) in [(4, true), (4000, false)] {
            let (n, len) = (40 + ids, 1000);
            let (mut d, _) = small_dex(n, 1);
            let long = d.len();
            d.push(0x80);
            d.push(0x01);
            d.extend(core::iter::repeat_n(b'x', len));
            d.push(0);
            for i in 40..n {
                put(&mut d, 0x70 + 4 * i, long);
            }
            let mut new = d.clone();
            new.extend_from_slice(&[0; 4]);
            assert_eq!(maps(&d, &new).is_some(), mapped, "{ids} IDs");
        }
    }

    /// The new file's protos with type lists of their own, overlapping (4 bytes apart in a run
    /// of one count), take their lists' bytes from a budget as the base's do: each was compared
    /// whole as it was interned (20,000 protos of 400 KB lists in 720 KB: 8 * 10^9 bytes; council
    /// round 17, Neon M2, Opus2 M2). Past 4 bytes a byte there are no maps.
    #[test]
    fn new_type_lists_take_their_bytes_from_a_budget() {
        for (protos, mapped) in [(4, true), (2000, false)] {
            let (base, _) = small_dex(40, 1);
            let (mut new, _) = small_dex(40, 1);
            // The new file's protos: a table of its own, each naming a list 4 bytes after the last.
            let table = new.len();
            new.resize(table + 12 * protos, 0);
            put(&mut new, 0x48, protos);
            put(&mut new, 0x4c, table);
            let run = new.len();
            let count = 2 * protos;
            new.resize(run + 4 * protos + 4 + 2 * count, 0);
            for at in (run..new.len() - 3).step_by(4) {
                put(&mut new, at, count);
            }
            for i in 0..protos {
                put(&mut new, table + 12 * i + 8, run + 4 * i);
            }
            assert_eq!(maps(&base, &new).is_some(), mapped, "{protos} protos");
        }
    }

    /// No offsets are mapped where the anchors' steps are spent (there are no maps then: the
    /// map's lists, 16 bytes an offset on i686 against the found ones' 12, were made anyway and
    /// grew infallibly; council round 17, Neon M3), and the map's lists grow fallibly.
    #[cfg(feature = "std")]
    #[test]
    fn offsets_are_mapped_only_with_steps_left_and_fallibly() {
        use crate::grow::faults;
        let found = alloc::vec![(1u64 << 32 | 2, 1), (3u64 << 32 | 5, 1)];
        assert_eq!(Offsets::from_anchors(found.clone()).map(|o| o.0), Some(alloc::vec![(1, 1), (3, 2)]));
        faults::fail(0);
        let refused = Offsets::from_anchors(found).is_none();
        faults::fail(usize::MAX);
        assert!(refused);
    }

    /// The anchors' growths (offsets found, methods and entries keyed) are fallible: failing any
    /// growth of `maps` gives no maps, never a panic or other maps (32-bit targets: past 2^27
    /// offsets, 16 bytes each on wasm32, doubled past what a `Vec` holds and panicked; council
    /// round 16, Neon M3).
    #[cfg(feature = "std")]
    #[test]
    fn failed_anchor_growths_give_no_maps() {
        use crate::grow::faults;
        // A class with an annotation directory (three entries naming one list of three sets) and
        // class data of three methods with code.
        let (mut d, class_off) = small_dex(40, 1);
        let set = d.len();
        d.extend_from_slice(&3u32.to_le_bytes());
        for _ in 0..3 {
            d.extend_from_slice(&u32::try_from(set).expect("an offset").to_le_bytes());
        }
        let list = d.len();
        d.extend_from_within(set..list);
        let dir = d.len();
        d.extend_from_slice(&[0; 12]);
        d.extend_from_slice(&3u32.to_le_bytes());
        for i in 0..3u32 {
            d.extend_from_slice(&i.to_le_bytes());
            d.extend_from_slice(&u32::try_from(list).expect("an offset").to_le_bytes());
        }
        put(&mut d, class_off + 20, dir);
        let data = d.len();
        put(&mut d, class_off + 24, data);
        d.extend_from_slice(&[0, 0, 3, 0]);
        for _ in 0..3 {
            d.extend_from_slice(&[1, 1, 0x70]);
        }
        let mut new = d.clone();
        new.extend_from_slice(&[0; 4]);
        faults::fail(usize::MAX);
        assert!(maps(&d, &new).is_some());
        let (seen, _) = faults::seen();
        for k in 0..seen {
            faults::fail(k);
            assert!(maps(&d, &new).is_none(), "growth {k} of {seen}");
        }
        faults::fail(usize::MAX);
        // An offset pair that cannot be noted: no maps.
        let mut anchors = Anchors::new(&d, &new);
        faults::fail(0);
        anchors.pair(Some(1), Some(2), 1);
        faults::fail(usize::MAX);
        assert_eq!(anchors.left, None);
    }
}
