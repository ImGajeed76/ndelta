//! Deltas after a history: the earlier versions of the data in order, each given whole or as
//! a delta after those before it. A delta names the versions it was made against by how far
//! back they are (1 = the version just before it); an ordinary delta is against the version
//! just before it, so a chain of ordinary deltas is a history as it is. Decoding rebuilds only
//! the versions the delta needs, and theirs in turn.
//!
//! The encoder picks the versions: the one just before, and those earlier ones that hold
//! parts of the new data it lacks (the other parent of a merge, text that came back), found
//! by sampling content-defined fingerprints. The delta is against them joined, nearest first,
//! or against the version before alone where that is smaller. Merge commits of rails and
//! rust-analyzer (240 changed files, level 3, both parents joined against parent 1 alone):
//! median per file 0.38x, total 0.21x; 5-version text histories: total 0.98x, median 1.00x.

use crate::prelude::*;
use crate::{encode_one, parallel, read_varint, write_varint, Error, Options};
use alloc::borrow::Cow;

/// First byte of a delta against several earlier versions (or one other than the last).
pub(crate) const HISTORY_BYTE: u8 = 0x08;

/// First bytes with the low bits `100`: a delta against the one version `2 + (byte >> 3)` back
/// (2-33), followed by the inner delta (any delta). The byte alone: the new data is that version
/// (a revert in one byte).
const fn is_ref(first: u8) -> bool {
    first & 7 == 0b100
}

/// The reference byte for the version `back` back (2-33).
#[allow(clippy::cast_possible_truncation)]
const fn ref_byte(back: usize) -> u8 {
    ((back - 2) as u8) << 3 | 0b100
}

/// Keeps [`crate::Base`] to the types implemented here.
pub trait Sealed {}
impl Sealed for [u8] {}
impl Sealed for [Version<'_>] {}

/// An earlier version of the data, as the caller has it.
#[derive(Clone, Copy, Debug)]
pub enum Version<'a> {
    /// The version itself.
    Data(&'a [u8]),
    /// A delta that rebuilds it from the versions before it.
    Delta(&'a [u8]),
}

/// Versions the encoder looks back at for parts the version before lacks: each is rebuilt and
/// fingerprinted.
const LOOK_BACK: usize = 16;

/// Bytes of earlier versions (beyond the one before) the encoder looks at at most: the
/// look-back ends before the version that would pass them, so versions of huge files are
/// rebuilt and kept only within it.
const LOOK_BYTES: usize = 1 << 30;

/// Versions a delta names at most beyond the one before: each costs a little in every copy's
/// distance from the others.
const MAX_OTHERS: usize = 7;

/// Fingerprints an earlier version must supply (missing from the version before) to be named.
const MIN_GAIN: usize = 2;

/// Whether `delta` names its versions (rather than being against the one before).
pub(crate) fn is_layer(delta: &[u8]) -> bool {
    delta.first().is_some_and(|&b| b == HISTORY_BYTE || is_ref(b))
}

/// How far back the versions a delta was made against are (increasing, from 1), and the inner
/// delta: after the layer byte, a varint count and per version a varint gap (the first: how
/// far back less one; then the distance from the previous less one).
pub(crate) fn refs(delta: &[u8]) -> Result<(Vec<usize>, &[u8]), Error> {
    if !is_layer(delta) {
        return Ok((vec![1], delta));
    }
    if delta[0] != HISTORY_BYTE {
        return Ok((vec![usize::from(delta[0] >> 3) + 2], &delta[1..]));
    }
    let mut at = 1;
    let mut next = || -> Result<usize, Error> {
        let (value, used) = read_varint(&delta[at..])?;
        at += used;
        usize::try_from(value).map_err(|_| Error::Corrupt)
    };
    let count = next()?;
    // Each version takes a byte at least.
    if count == 0 || count > delta.len() {
        return Err(Error::Corrupt);
    }
    let mut back = Vec::with_capacity(count);
    let mut last = 0usize;
    for _ in 0..count {
        last = last.checked_add(next()?).and_then(|v| v.checked_add(1)).ok_or(Error::Corrupt)?;
        back.push(last);
    }
    let rest = &delta[at..];
    if is_layer(rest) {
        return Err(Error::Corrupt);
    }
    Ok((back, rest))
}

/// The versions at `wanted` (indices into `history`), rebuilt where given as deltas; those
/// not wanted are `None`. Only the deltas the wanted ones need are decoded, each once, and
/// rebuilt versions are dropped once nothing later needs them.
fn rebuild<'a>(history: &[Version<'a>], wanted: &[usize], limit: usize) -> Result<Vec<Option<Cow<'a, [u8]>>>, Error> {
    let n = history.len();
    // Which versions are needed (the wanted ones, and the bases of needed deltas), and the
    // last version that needs each.
    let mut needed = vec![false; n];
    let mut last_use = vec![0usize; n];
    for &k in wanted {
        needed[k] = true;
        last_use[k] = n;
    }
    let mut bases: Vec<Vec<usize>> = vec![Vec::new(); n];
    for k in (0..n).rev() {
        if let (true, Version::Delta(delta)) = (needed[k], history[k]) {
            // The first version's delta is against nothing (as `encode` writes it).
            if k == 0 && !is_layer(delta) {
                continue;
            }
            for back in refs(delta)?.0 {
                let j = k.checked_sub(back).ok_or(Error::NeedsEarlier(n - k + back))?;
                needed[j] = true;
                last_use[j] = last_use[j].max(k);
                bases[k].push(j);
            }
        }
    }
    let mut out: Vec<Option<Cow<'a, [u8]>>> = (0..n).map(|_| None).collect();
    for k in 0..n {
        if !needed[k] {
            continue;
        }
        out[k] = Some(match history[k] {
            Version::Data(data) => Cow::Borrowed(data),
            Version::Delta(delta) => {
                let parts: Vec<&[u8]> = bases[k].iter().map(|&j| out[j].as_deref().expect("rebuilt before")).collect();
                Cow::Owned(decode_against(&parts, delta, limit)?)
            }
        });
        for &j in &bases[k] {
            if last_use[j] == k {
                out[j] = None;
            }
        }
    }
    Ok(out)
}

/// The delta decoded against `parts` (its versions, nearest first).
fn decode_against(parts: &[&[u8]], delta: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let (_, inner) = refs(delta)?;
    if let ([one], [first]) = (parts, delta)
        && is_ref(*first)
    {
        if one.len() > limit {
            return Err(Error::TooLarge);
        }
        return Ok(one.to_vec());
    }

    if let [one] = parts {
        return crate::decode_one(one, inner, limit);
    }
    crate::decode_one(&parts.concat(), inner, limit)
}

/// The data `delta` rebuilds after `history`.
pub(crate) fn decode(history: &[Version], delta: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let n = history.len();
    // A first version: its delta is against nothing (as `encode` writes it).
    if n == 0 && !is_layer(delta) {
        return crate::decode_one(&[], delta, limit);
    }
    let (back, _) = refs(delta)?;
    let wanted = back
        .iter()
        .map(|&b| n.checked_sub(b).ok_or(Error::NeedsEarlier(b)))
        .collect::<Result<Vec<_>, _>>()?;
    let versions = rebuild(history, &wanted, limit)?;
    let parts: Vec<&[u8]> = wanted.iter().map(|&j| versions[j].as_deref().expect("rebuilt")).collect();
    decode_against(&parts, delta, limit)
}

/// Content-defined fingerprints of a version, distinct (in no particular order), and a table
/// of them: a hash of the 16 bytes before each position where a gear hash of the bytes before
/// it has its top 4 bits zero (one in 16 positions on average, the same in every version
/// holding the same text).
#[derive(Debug, Clone)]
struct Prints {
    distinct: Vec<u64>,
    table: Table,
}

impl Prints {
    fn of(data: &[u8]) -> Self {
        let mut list = Vec::with_capacity(data.len() / 16 + 1);
        for_each_print(data, |_, f| list.push(f));
        let (distinct, table, _) = Table::distinct(&list);
        Self { distinct, table }
    }

    fn holds(&self, f: u64) -> bool {
        self.table.find(&self.distinct, f).is_some()
    }
}

/// Positions of fingerprints in a list by their top bits (open addressing, at most half
/// full): fingerprints are hashes, so their top bits spread them evenly, and a lookup takes a
/// probe or two (a binary search's branches are mispredicted).
#[derive(Debug, Clone)]
struct Table {
    /// Positions in the list plus one; 0 is a free slot.
    slots: Vec<u32>,
    shift: u32,
}

impl Table {
    /// The table of `prints`; of equal ones the first.
    fn new(prints: &[u64]) -> Self {
        let size = (prints.len() * 2).next_power_of_two().max(64);
        let mut table = Self { slots: vec![0; size], shift: 64 - size.trailing_zeros() };
        for (i, &f) in prints.iter().enumerate() {
            let mut at = table.home(f);
            loop {
                match table.slots[at] {
                    0 => {
                        table.slots[at] = u32::try_from(i + 1).expect("fingerprints of at most 64 GiB");
                        break;
                    }
                    s if prints[s as usize - 1] == f => break,
                    _ => at = (at + 1) & (size - 1),
                }
            }
        }
        table
    }

    /// The distinct fingerprints of `list` (in the order they first occur), their table, and
    /// for each of `list` its place among them.
    fn distinct(list: &[u64]) -> (Vec<u64>, Self, Vec<u32>) {
        let size = (list.len() * 2).next_power_of_two().max(64);
        let mut table = Self { slots: vec![0; size], shift: 64 - size.trailing_zeros() };
        let mut prints = Vec::with_capacity(list.len());
        let place = list
            .iter()
            .map(|&f| {
                let mut at = table.home(f);
                loop {
                    match table.slots[at] {
                        0 => {
                            prints.push(f);
                            let place = u32::try_from(prints.len()).expect("fingerprints of at most 64 GiB");
                            table.slots[at] = place;
                            break place - 1;
                        }
                        s if prints[s as usize - 1] == f => break s - 1,
                        _ => at = (at + 1) & (size - 1),
                    }
                }
            })
            .collect();
        (prints, table, place)
    }

    /// The first slot `f` may be in: its top bits.
    #[allow(clippy::cast_possible_truncation)]
    const fn home(&self, f: u64) -> usize {
        (f >> self.shift) as usize
    }

    /// Where `f` is in `prints` (the list the table was made of).
    fn find(&self, prints: &[u64], f: u64) -> Option<usize> {
        let mut at = self.home(f);
        loop {
            match self.slots[at] {
                0 => return None,
                s if prints[s as usize - 1] == f => return Some(s as usize - 1),
                _ => at = (at + 1) & (self.slots.len() - 1),
            }
        }
    }
}

/// The length of the common start of `a` and `b`.
fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut at = 0;
    while at + 1024 <= n && a[at..at + 1024] == b[at..at + 1024] {
        at += 1024;
    }
    while at + 8 <= n {
        let word = |s: &[u8]| u64::from_le_bytes(s[at..at + 8].try_into().expect("8 bytes"));
        let differ = word(a) ^ word(b);
        if differ != 0 {
            return at + differ.trailing_zeros() as usize / 8;
        }
        at += 8;
    }
    at + a[at..n].iter().zip(&b[at..n]).take_while(|(x, y)| x == y).count()
}

/// Bytes an earlier version must match the new one for at least after an anchor to skip
/// ahead there.
const MIN_RUN: usize = 128;

/// Bytes hashed at first after a difference; doubled while no cut realigns.
const FIRST_PIECE: usize = 64;

/// Whether a fingerprint is an anchor: one in four, by value, so the same in every version.
const fn is_anchor(f: u64) -> bool {
    f.trailing_zeros() >= 2
}

/// Where some of a version's cuts are: the cuts of wanted fingerprints and of anchors.
#[derive(Debug, Clone)]
struct Cuts {
    /// Cuts of wanted fingerprints, increasing, with their places in the wanted list.
    wanted: Vec<(usize, u32)>,
    /// Cuts of anchors, increasing, their fingerprints, and a table of those.
    anchored: Vec<usize>,
    anchors: Vec<u64>,
    table: Table,
}

/// A version known by some of its cuts. An earlier (or later) version is compared with it,
/// and where they match, the other one's cuts are its cuts (a cut depends on the 64 bytes up
/// to it); only where they differ is the other one hashed, and it becomes known in turn. Each
/// earlier version is compared with the next newer one (they differ least).
struct Known<'a> {
    data: &'a [u8],
    /// Its cuts; of anchors, those hashed here only unless they are kept for good
    /// ([`Keep::All`]): the others are the version's it was compared with, where `shared` says.
    cuts: Cuts,
    /// Where `data` matches the version it was compared with: `data[from..to]` is that one's
    /// from `there`, as `(there, from, to)` by `there`; and for each, the one of it and those
    /// before it reaching furthest in that version (they may overlap there).
    shared: Vec<(usize, usize, usize)>,
    reach: Vec<u32>,
}

/// Which cuts [`Known::beside`] keeps of the version it looks at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Its anchors only.
    Anchors,
    /// Its anchors and wanted cuts.
    Wanted,
    /// Its anchors, wanted cuts and the others (listed apart, with their fingerprints).
    All,
}

/// The fingerprints of `new` and `new` known with all of them wanted (their places in the
/// distinct ones).
fn known_new(new: &[u8]) -> (Prints, Known<'_>) {
    let (lanes, len) = lanes(new.len());
    let mut lists: [Vec<(usize, u64)>; LANES] = Default::default();
    for_each_print(new, |cut, f| lists[(cut / len).min(lanes - 1)].push((cut, f)));
    let (cuts, list): (Vec<usize>, Vec<u64>) = lists.concat().into_iter().unzip();
    let (distinct, table, place) = Table::distinct(&list);
    let wanted = cuts.iter().copied().zip(place).collect();
    let (anchored, anchors): (Vec<usize>, Vec<u64>) = cuts.into_iter().zip(list).filter(|&(_, f)| is_anchor(f)).unzip();
    let cuts = Cuts { wanted, table: Table::new(&anchors), anchored, anchors };
    (Prints { distinct, table }, Known { data: new, cuts, shared: Vec::new(), reach: Vec::new() })
}

/// The cut of the anchor `f` in the last of `chain` (each version known by comparing it with
/// the one before it in `chain`), if it is one: hashed there, or in a version before it and
/// in what each later one shares with the one before.
fn anchor(chain: &[Known], f: u64) -> Option<usize> {
    if !is_anchor(f) {
        return None;
    }
    'versions: for (k, known) in chain.iter().enumerate().rev() {
        let Some(i) = known.cuts.table.find(&known.cuts.anchors, f) else {
            continue;
        };
        let mut cut = known.cuts.anchored[i];
        for later in &chain[k + 1..] {
            let at = later.shared.partition_point(|&(there, _, _)| there <= cut);
            match at.checked_sub(1).map(|i| later.shared[later.reach[i] as usize]) {
                Some((there, from, to)) if cut < there + (to - from) => cut = cut - there + from,
                _ => continue 'versions,
            }
        }
        return Some(cut);
    }
    None
}

/// `shared` (see [`Known::shared`]) sorted, and for each the one of it and those before reaching
/// furthest.
fn furthest(shared: &mut [(usize, usize, usize)]) -> Vec<u32> {
    shared.sort_unstable();
    let end = |(there, from, to): (usize, usize, usize)| there + (to - from);
    let mut furthest = 0;
    (0..shared.len())
        .map(|i| {
            if end(shared[i]) > end(shared[furthest]) {
                furthest = i;
            }
            u32::try_from(furthest).expect("fewer")
        })
        .collect()
}

impl Known<'_> {
    /// Which of `wanted` (`table` of them, the places this version's wanted cuts name) `data`
    /// holds, and `data` known as `keep` says; with [`Keep::All`] also its other cuts. This
    /// version is the last of `chain` ([`anchor`]).
    fn beside<'d>(chain: &[Self], data: &'d [u8], wanted: &[u64], table: &Table, keep: Keep) -> (Vec<bool>, Known<'d>, Vec<(usize, u64)>) {
        let this = chain.last().expect("a version to compare with");
        let base = this.data;
        let mut hit = vec![false; wanted.len()];
        let mut known = (Vec::new(), Vec::new(), Vec::new());
        let mut others = Vec::new();
        let mut shared = Vec::new();
        // The cuts of `data` at `from..to`: this version's from `there` on (its anchors copied
        // only to be kept for good).
        let take = |from: usize, to: usize, there: usize, hit: &mut [bool], known: &mut (Vec<(usize, u32)>, Vec<usize>, Vec<u64>), shared: &mut Vec<(usize, usize, usize)>| {
            let start = this.cuts.wanted.partition_point(|&(cut, _)| cut < there);
            for &(cut, j) in this.cuts.wanted[start..].iter().take_while(|&&(cut, _)| cut < there + (to - from)) {
                hit[j as usize] = true;
                if keep != Keep::Anchors {
                    known.0.push((cut - there + from, j));
                }
            }
            if keep != Keep::All {
                shared.push((there, from, to));
                return;
            }
            let start = this.cuts.anchored.partition_point(|&cut| cut < there);
            for (&cut, &f) in this.cuts.anchored[start..].iter().zip(&this.cuts.anchors[start..]).take_while(|&(&cut, _)| cut < there + (to - from)) {
                known.1.push(cut - there + from);
                known.2.push(f);
            }
        };
        // Cuts before `at` are this version's (their hash windows from the start included).
        // Where they differ, cuts are hashed in pieces that double while none realigns (wholly
        // different versions are hashed four lanes at a time), and of the cuts in a piece the
        // first that matches this version for long enough (at the same distance as before, or
        // as an anchor) is taken.
        let mut at = common(data, base);
        take(0, at, 0, &mut hit, &mut known, &mut shared);
        let mut piece = FIRST_PIECE;
        // After a realigning cut: where the bytes whose cuts are this version's start and end,
        // and where they start in this version.
        let mut skip: Option<(usize, usize, usize)> = None;
        // How far this version's bytes are ahead of `data`'s where they last matched: after a
        // change that keeps the length, they match again at the same distance.
        let mut ahead = 0isize;
        // Cuts before this were tried for realigning.
        let mut tried = 0;
        let mut cuts = Vec::new();
        let mut lists: [Vec<(usize, u64)>; LANES] = Default::default();
        while at < data.len() {
            let end = (at + piece).min(skip.map_or(data.len(), |(from, _, _)| from));
            // Each lane's cuts come in order: the lanes one after the other are.
            let (lanes, len) = lanes(end - at);
            cuts.clear();
            if lanes == 1 {
                prints_in(data, at, end, |q, f| cuts.push((q, f)));
            } else {
                lists.iter_mut().for_each(Vec::clear);
                prints_in(data, at, end, |q, f| lists[((q - at) / len).min(lanes - 1)].push((q, f)));
                for list in &lists {
                    cuts.extend_from_slice(list);
                }
            }
            if skip.is_none() {
                for &(q, f) in &cuts {
                    if q < tried {
                        continue;
                    }
                    let x = q.wrapping_add_signed(ahead);
                    let Some(x) = (if (16..=base.len()).contains(&x) && data[q - 16..q] == base[x - 16..x] { Some(x) } else { anchor(chain, f) }) else {
                        continue;
                    };
                    let run = if data[q - 16..q] == base[x - 16..x] { common(&data[q..], &base[x..]) } else { 0 };
                    // A cut within a match too short ends at the same difference.
                    tried = q + run;
                    // From 16 before the cut on, `data` matches: cuts whose 64 bytes of hash
                    // lie there are this version's.
                    if run >= MIN_RUN {
                        skip = Some((q + 48, q + run, x + 48));
                        break;
                    }
                }
            }
            let upto = skip.map_or(end, |(from, _, _)| from.min(end));
            for &(q, f) in cuts.iter().take_while(|&&(q, _)| q < upto) {
                if let Some(j) = table.find(wanted, f) {
                    hit[j] = true;
                    if keep != Keep::Anchors {
                        known.0.push((q, u32::try_from(j).expect("fewer")));
                    }
                } else if keep == Keep::All {
                    others.push((q, f));
                }
                if is_anchor(f) {
                    known.1.push(q);
                    known.2.push(f);
                }
            }
            match skip {
                Some((from, to, there)) if from <= end => {
                    take(from, to, there, &mut hit, &mut known, &mut shared);
                    ahead = there.wrapping_sub(from).cast_signed();
                    at = to;
                    skip = None;
                    piece = FIRST_PIECE;
                }
                _ => {
                    at = end;
                    piece = (piece * 2).min(1 << 16);
                }
            }
        }
        let (wanted, anchored, anchors) = known;
        let table = Table::new(&anchors);
        let reach = furthest(&mut shared);
        (hit, Known { data, cuts: Cuts { wanted, anchored, anchors, table }, shared, reach }, others)
    }
}

/// The gear hash's value per byte.
static GEAR: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut k = 0;
    while k < 256 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        table[k] = state;
        k += 1;
    }
    table
};

/// The gear hash after `byte`: older bytes shift out, so it depends on the last 64 only.
fn step(hash: u64, byte: u8) -> u64 {
    (hash << 1).wrapping_add(GEAR[usize::from(byte)])
}

/// Whether a gear hash marks a cut (one in 16).
const fn is_cut(hash: u64) -> bool {
    hash < 1 << 60
}

/// The fingerprint of the cut at `cut` of `data`: a hash of the 16 bytes before it.
fn print(data: &[u8], cut: usize) -> u64 {
    let (low, high) = data[cut - 16..cut].split_at(8);
    let low = u64::from_le_bytes(low.try_into().expect("8 bytes"));
    let high = u64::from_le_bytes(high.try_into().expect("8 bytes"));
    let f = (low.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ high).wrapping_mul(0xd6e8_feb8_6659_fd93);
    f ^ (f >> 32)
}

/// Lanes hashed side by side.
const LANES: usize = 4;

/// How many lanes hash `len` bytes side by side, and the length of each (the last also takes
/// the bytes left over).
const fn lanes(len: usize) -> (usize, usize) {
    if len / LANES >= 4 * 64 { (LANES, len / LANES) } else { (1, len) }
}

/// Calls `found` with each cut of `data` (see [`fingerprints`]) and its fingerprint: in
/// increasing order within each of the quarters hashed side by side (see [`lanes`]).
fn for_each_print(data: &[u8], found: impl FnMut(usize, u64)) {
    prints_in(data, 0, data.len(), found);
}

/// [`for_each_print`] for the cuts of `data` at `from..to`.
fn prints_in(data: &[u8], from: usize, to: usize, mut found: impl FnMut(usize, u64)) {
    // A byte's gear hash depends on the 64 bytes up to it only (older ones are shifted out), so
    // four quarters of the data are hashed side by side, each from 64 bytes before its start:
    // four independent chains instead of one (the shift and add of each byte wait on the last).
    // The cuts of each stretch of 64 bytes are gathered as bits without a branch per byte (one
    // in 16 is taken, at random: a branch on it was mispredicted often), then hashed.
    const STRETCH: usize = 64;
    let (lanes, len) = lanes(to - from);
    let mut hash = [0u64; LANES];
    for (lane, hash) in hash.iter_mut().enumerate().take(lanes) {
        let start = from + lane * len;
        *hash = data[start.saturating_sub(64)..start].iter().fold(0, |h, &b| step(h, b));
    }
    // A cut shifts its bit in from the bottom, so the first byte of a stretch ends up highest.
    let shift_in = |cuts: u64, hash: u64| cuts.wrapping_add(cuts).wrapping_add(u64::from(is_cut(hash)));
    for start in (0..len).step_by(STRETCH) {
        let end = (start + STRETCH).min(len);
        let mut cuts = [0u64; LANES];
        if lanes == LANES {
            let part = |lane: usize| &data[from + lane * len + start..from + lane * len + end];
            for (((&a, &b), &c), &d) in part(0).iter().zip(part(1)).zip(part(2)).zip(part(3)) {
                for (lane, byte) in [a, b, c, d].into_iter().enumerate() {
                    hash[lane] = step(hash[lane], byte);
                    cuts[lane] = shift_in(cuts[lane], hash[lane]);
                }
            }
        } else {
            for &byte in &data[from + start..from + end] {
                hash[0] = step(hash[0], byte);
                cuts[0] = shift_in(cuts[0], hash[0]);
            }
        }
        for (lane, mut cuts) in cuts.into_iter().enumerate() {
            while cuts != 0 {
                let bit = cuts.ilog2();
                let cut = from + lane * len + end - 1 - bit as usize;
                if cut >= 16 {
                    found(cut, print(data, cut));
                }
                cuts ^= 1 << bit;
            }
        }
    }
    // The bytes after the last quarter's even share, continuing its chain.
    if lanes == LANES {
        let mut last = hash[LANES - 1];
        for (at, &byte) in data[..to].iter().enumerate().skip(from + LANES * len) {
            last = step(last, byte);
            if is_cut(last) {
                found(at, print(data, at));
            }
        }
    }
}

/// Where the versions the encoder looks at start among the last `n` (of lengths `len`): the
/// version before, and earlier ones nearest first, at most [`LOOK_BACK`] of them and
/// [`LOOK_BYTES`] in all.
fn look_from(n: usize, len: impl Fn(usize) -> usize) -> usize {
    let mut start = n.saturating_sub(1);
    let mut looked = 0usize;
    for k in (n.saturating_sub(LOOK_BACK + 1)..start).rev() {
        looked = looked.saturating_add(len(k));
        if looked > LOOK_BYTES {
            break;
        }
        start = k;
    }
    start
}

/// The length of each version of `history`: from the deltas' headers where given as deltas
/// (`None` where one does not tell).
fn lengths(history: &[Version]) -> Option<Vec<usize>> {
    let mut out: Vec<usize> = Vec::with_capacity(history.len());
    for (k, version) in history.iter().enumerate() {
        let len = match *version {
            Version::Data(data) => data.len(),
            // The first version's delta is against nothing (as `encode` writes it).
            Version::Delta(delta) if k == 0 && !is_layer(delta) => crate::decoded_len(0, delta).ok()?,
            Version::Delta(delta) => {
                let (backs, inner) = refs(delta).ok()?;
                let bases = backs.iter().map(|&b| Some(out[k.checked_sub(b)?])).sum::<Option<usize>>()?;
                if inner.is_empty() { bases } else { crate::decoded_len(bases, inner).ok()? }
            }
        };
        out.push(len);
    }
    Some(out)
}

/// A delta of `new` after `history`.
pub(crate) fn encode(history: &[Version], new: &[u8], options: Options) -> Result<Vec<u8>, Error> {
    let n = history.len();
    if n == 0 {
        return Ok(encode_one(&[], new, options));
    }
    // The version before, and earlier ones nearest first within the look-back.
    let start = lengths(history).map_or(n.saturating_sub(LOOK_BACK + 1), |len| look_from(n, |k| len[k]));
    let wanted: Vec<usize> = (start..n).rev().collect();
    let versions = rebuild(history, &wanted, usize::MAX)?;
    let window: Vec<&[u8]> = wanted.iter().rev().map(|&k| versions[k].as_deref().expect("rebuilt")).collect();
    // The earlier versions are looked at once: the version before beside the new one, the
    // others each beside the next newer one.
    Ok(encode_window(&window, new, options, |before| picks(&window, before, new)))
}

/// The earlier versions of `window` (indices; the last is `before`) holding fingerprints of
/// `new` that `before` lacks, as [`pick`] chooses them.
fn picks(window: &[&[u8]], before: &[u8], new: &[u8]) -> Picks {
    let (prints, known) = known_new(new);
    let (hit, last, _) = Known::beside(core::slice::from_ref(&known), before, &prints.distinct, &prints.table, Keep::Anchors);
    let missing: Vec<u64> = prints.distinct.iter().zip(hit).filter_map(|(&f, hit)| (!hit).then_some(f)).collect();
    let table = Table::new(&missing);
    let mut chain = vec![known, last];
    let candidates = window[..window.len() - 1]
        .iter()
        .enumerate()
        .rev()
        .filter(|&(_, &v)| v != before)
        .map(|(k, &v)| {
            let (hit, next, _) = Known::beside(&chain, v, &missing, &table, Keep::Wanted);
            chain.push(next);
            (k, (0..).zip(hit).filter_map(|(j, hit)| hit.then_some(j)).collect())
        });
    pick(&missing, candidates)
}

/// Research: how far back each version is that `encode` would join (1 first, then the picked
/// earlier versions increasing), given the last versions whole (oldest first).
#[cfg(feature = "research")]
#[doc(hidden)]
#[must_use]
pub fn research_backs(window: &[&[u8]], new: &[u8]) -> (Vec<usize>, usize, usize) {
    let n = window.len();
    let Some(&before) = window.last() else { return (Vec::new(), 0, 0) };
    let Picks { mut others, missing, supplied } = if n > 1 { picks(window, before, new) } else { Picks { others: Vec::new(), missing: 0, supplied: 0 } };
    others.sort_unstable_by(|a, b| b.cmp(a));
    (core::iter::once(1).chain(others.iter().map(|&k| n - k)).collect(), missing, supplied)
}

/// Of the earlier versions (`candidates`, nearest first: index in the window and the places of
/// the `missing` fingerprints each holds), greedily the one that supplies most of what is
/// still missing, while one supplies at least [`MIN_GAIN`], at most [`MAX_OTHERS`]. Candidates
/// are only looked at if that many are missing.
fn pick(missing: &[u64], candidates: impl Iterator<Item = (usize, Vec<u32>)>) -> Picks {
    let mut others = Vec::new();
    if missing.len() < MIN_GAIN {
        return Picks { others, missing: missing.len(), supplied: 0 };
    }
    let mut candidates: Vec<(usize, Vec<u32>)> = candidates.collect();
    let mut still = vec![true; missing.len()];
    while others.len() < MAX_OTHERS {
        let best = candidates
            .iter()
            .enumerate()
            .map(|(i, (_, p))| (p.iter().filter(|&&j| still[j as usize]).count(), i))
            .max_by_key(|&(gain, i)| (gain, core::cmp::Reverse(i)));
        let Some((_, i)) = best.filter(|&(gain, _)| gain >= MIN_GAIN) else {
            break;
        };
        let (k, p) = candidates.swap_remove(i);
        for j in p {
            still[j as usize] = false;
        }
        others.push(k);
    }
    let supplied = still.iter().filter(|&&s| !s).count();
    Picks { others, missing: missing.len(), supplied }
}

/// The earlier versions [`pick`] chose, with how many fingerprints of the new data the version
/// before lacks and how many of them they hold.
struct Picks {
    others: Vec<usize>,
    #[cfg_attr(not(feature = "research"), allow(dead_code))]
    missing: usize,
    #[cfg_attr(not(feature = "research"), allow(dead_code))]
    supplied: usize,
}

/// A delta of `new` after the versions `window` (oldest first, the version before and the
/// look-back as [`look_from`] bounds it; names reach back from its end), with the earlier
/// versions (beyond the one before) `pick` names from their fingerprints, given the version
/// before.
fn encode_window(window: &[&[u8]], new: &[u8], options: Options, pick: impl FnOnce(&[u8]) -> Picks) -> Vec<u8> {
    let n = window.len();
    let Some(&before) = window.last() else {
        return encode_one(&[], new, options);
    };
    let versions: Vec<Option<Cow<'_, [u8]>>> = window.iter().map(|&v| Some(Cow::Borrowed(v))).collect();
    let wanted: Vec<usize> = (0..n).rev().collect();
    // The new data is an earlier version again (a revert): one byte names it.
    if before != new
        && let Some(&k) = wanted[1..].iter().find(|&&k| n - k <= 33 && window[k] == new)
    {
        return vec![ref_byte(n - k)];
    }
    let mut others = if n > 1 { pick(before).others } else { Vec::new() };
    if new.len() <= SMALL_TRY && n > 1 {
        return small(&versions, &wanted, &others, new, options);
    }
    if others.is_empty() {
        return encode_one(before, new, options);
    }
    others.sort_unstable_by(|a, b| b.cmp(a));
    let backs: Vec<usize> = core::iter::once(1).chain(others.iter().map(|&k| n - k)).collect();
    let joined = join(&versions, &backs, n);
    // Both at once, as the font and base64 layers do: each alone leaves threads idle on small
    // inputs.
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => encode_one(before, new, options),
        _ => encode_one(&joined, new, options),
    });
    let inner = both.pop().expect("two deltas");
    let alone = both.pop().expect("two deltas");
    let out = layered(&backs, &inner);
    if out.len() < alone.len() { out } else { alone }
}

/// A version history encoded or decoded one version at a time: keeps the versions the encoder
/// looks back at (the last 17, of at most 1 GiB beyond the latest) and their fingerprints, so
/// each step costs one delta, not a rebuild of the history. Its deltas are those
/// [`crate::encode`] makes after the same history.
///
/// ```
/// let mut writer = ndelta::Chain::new(ndelta::Options::default());
/// let deltas: Vec<Vec<u8>> = ["Hello", "Hello World", "Hello"].iter().map(|v| writer.push(v.as_bytes())).collect();
/// let mut reader = ndelta::Chain::new(ndelta::Options::default());
/// for (delta, v) in deltas.iter().zip(["Hello", "Hello World", "Hello"]) {
///     assert_eq!(reader.read(delta).unwrap(), v.as_bytes());
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Chain {
    options: Options,
    versions: alloc::collections::VecDeque<Vec<u8>>,
    /// Each version's fingerprints, made when first needed.
    prints: alloc::collections::VecDeque<Option<Prints>>,
    /// Where the latest version's cuts are (all, as places in its fingerprints), if known: the
    /// next version is compared with it and hashed only where they differ.
    latest: Option<Cuts>,
}

impl Chain {
    /// An empty history.
    #[must_use]
    pub fn new(options: Options) -> Self {
        Self { options, versions: alloc::collections::VecDeque::new(), prints: alloc::collections::VecDeque::new(), latest: None }
    }

    /// The history `history` continued: its last versions are rebuilt once.
    ///
    /// # Panics
    ///
    /// Never: every version it asks for is rebuilt.
    ///
    /// # Errors
    ///
    /// As [`crate::decode`], for the deltas in `history`.
    pub fn after(history: &[Version], options: Options) -> Result<Self, Error> {
        let n = history.len();
        let start = lengths(history).map_or(n.saturating_sub(LOOK_BACK + 1), |len| look_from(n, |k| len[k]));
        let wanted: Vec<usize> = (start..n).collect();
        let versions = rebuild(history, &wanted, usize::MAX)?;
        let mut chain = Self::new(options);
        for k in wanted {
            chain.remember(versions[k].as_deref().expect("rebuilt").to_vec(), None, None);
        }
        Ok(chain)
    }

    /// The delta of `new` after the versions so far; `new` becomes the latest.
    pub fn push(&mut self, new: &[u8]) -> Vec<u8> {
        let window: Vec<&[u8]> = self.versions.iter().map(|v| &v[..]).collect();
        let (prints, latest) = (&mut self.prints, &mut self.latest);
        let mut made = None;
        let delta = encode_window(&window, new, self.options, |before| {
            // The new version beside the version before: its cuts where they match are the
            // version before's, and the missing fingerprints are those of the cuts hashed where
            // they differ that the version before lacks.
            let n = window.len();
            let (held, cuts) = if let (Some(p), Some(cuts)) = (prints[n - 1].take(), latest.take()) {
                (p, cuts)
            } else {
                let (p, known) = known_new(before);
                (p, known.cuts)
            };
            let (hit, known, others) = Known::beside(&[Known { data: before, cuts, shared: Vec::new(), reach: Vec::new() }], new, &held.distinct, &held.table, Keep::All);
            let fresh: Vec<u64> = others.iter().map(|&(_, f)| f).collect();
            let (missing, _, fresh_place) = Table::distinct(&fresh);
            made = Some(Self::made(&held, &hit, known.cuts, &others, &missing, &fresh_place));
            prints[n - 1] = Some(held);
            let candidates = (0..n - 1).rev().filter(|&k| window[k] != before).map(|k| {
                let p = prints[k].get_or_insert_with(|| Prints::of(window[k]));
                (k, (0..).zip(&missing).filter_map(|(j, &f)| p.holds(f).then_some(j)).collect())
            });
            pick(&missing, candidates)
        });
        let (p, cuts) = made.map_or((None, None), |(p, c)| (Some(p), Some(c)));
        self.remember(new.to_vec(), p, cuts);
        delta
    }

    /// The new version's fingerprints and cuts from those beside the version before
    /// (`held`): its fingerprints are those of the version before it holds (`hit`) and the
    /// `missing` ones; `cuts` (places among the version before's) and `others` (places in
    /// `fresh_place`) both name them.
    fn made(held: &Prints, hit: &[bool], cuts: Cuts, others: &[(usize, u64)], missing: &[u64], fresh_place: &[u32]) -> (Prints, Cuts) {
        let mut place = vec![u32::MAX; held.distinct.len()];
        let mut distinct = Vec::with_capacity(missing.len() + hit.len());
        for (j, &f) in held.distinct.iter().enumerate() {
            if hit[j] {
                place[j] = u32::try_from(distinct.len()).expect("fewer");
                distinct.push(f);
            }
        }
        let first = u32::try_from(distinct.len()).expect("fewer");
        distinct.extend_from_slice(missing);
        // Both lists of cuts are increasing: merged.
        let mut wanted = Vec::with_capacity(cuts.wanted.len() + others.len());
        let mut fresh = others.iter().zip(fresh_place).map(|(&(cut, _), &m)| (cut, first + m)).peekable();
        for (cut, j) in cuts.wanted {
            while let Some(&f) = fresh.peek().filter(|&&(c, _)| c < cut) {
                wanted.push(f);
                fresh.next();
            }
            wanted.push((cut, place[j as usize]));
        }
        wanted.extend(fresh);
        let table = Table::new(&distinct);
        (Prints { distinct, table }, Cuts { wanted, ..cuts })
    }

    /// The version `delta` (made after the versions so far) rebuilds; it becomes the latest.
    ///
    /// # Errors
    ///
    /// As [`crate::decode`]; [`Error::NeedsEarlier`] for a delta reaching back past the
    /// versions kept.
    pub fn read(&mut self, delta: &[u8]) -> Result<Vec<u8>, Error> {
        self.read_with_limit(delta, usize::MAX)
    }

    /// [`Chain::read`] refusing output over `limit` bytes.
    ///
    /// # Errors
    ///
    /// As [`Chain::read`], and [`Error::TooLarge`].
    pub fn read_with_limit(&mut self, delta: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
        let history: Vec<Version> = self.versions.iter().map(|v| Version::Data(v)).collect();
        let data = decode(&history, delta, limit)?;
        self.remember(data.clone(), None, None);
        Ok(data)
    }

    /// Keeps `version` as the latest, with its fingerprints and cuts if known, and of the
    /// others those the encoder looks at.
    fn remember(&mut self, version: Vec<u8>, prints: Option<Prints>, cuts: Option<Cuts>) {
        self.versions.push_back(version);
        self.prints.push_back(prints);
        self.latest = cuts;
        let start = look_from(self.versions.len(), |k| self.versions[k].len());
        self.versions.drain(..start);
        self.prints.drain(..start);
    }
}

/// New data up to this size is encoded against each earlier version of the look-back alone and
/// against all of them joined, and the smallest delta kept: fingerprints of 16 bytes miss the
/// versions such small data shares (a 12-byte version that is an earlier one again), and each
/// encode takes microseconds.
const SMALL_TRY: usize = 4096;

/// The smallest delta of small `new` against the version before, each other distinct version of
/// `wanted` alone, the version before with those the fingerprints picked (`others`), or all of
/// them joined.
fn small(versions: &[Option<Cow<'_, [u8]>>], wanted: &[usize], others: &[usize], new: &[u8], options: Options) -> Vec<u8> {
    let n = versions.len();
    let data = |k: usize| versions[k].as_deref().expect("rebuilt");
    let mut distinct: Vec<usize> = Vec::new();
    for &k in wanted {
        if !distinct.iter().any(|&j| data(j) == data(k)) {
            distinct.push(k);
        }
    }
    let mut best = encode_one(data(n - 1), new, options);
    for &k in &distinct[1..] {
        let delta = layered(&[n - k], &encode_one(data(k), new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    if !others.is_empty() {
        let mut picked = others.to_vec();
        picked.sort_unstable_by(|a, b| b.cmp(a));
        let backs: Vec<usize> = core::iter::once(1).chain(picked.iter().map(|&k| n - k)).collect();
        let delta = layered(&backs, &encode_one(&join(versions, &backs, n), new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    if distinct.len() > 2 {
        let backs: Vec<usize> = distinct.iter().map(|&k| n - k).collect();
        let delta = layered(&backs, &encode_one(&join(versions, &backs, n), new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    best
}

/// The versions `backs` back (increasing) joined, nearest first.
fn join(versions: &[Option<Cow<'_, [u8]>>], backs: &[usize], n: usize) -> Vec<u8> {
    let parts: Vec<&[u8]> = backs.iter().map(|&b| versions[n - b].as_deref().expect("rebuilt")).collect();
    parts.concat()
}

/// The layer's header naming the versions `backs` back (increasing), then `inner`: one byte for
/// a single version 2-33 back, else the general header.
fn layered(backs: &[usize], inner: &[u8]) -> Vec<u8> {
    if let [back @ 2..=33] = *backs {
        return [&[ref_byte(back)][..], inner].concat();
    }
    let mut out = Vec::with_capacity(inner.len() + 2 + 2 * backs.len());
    out.push(HISTORY_BYTE);
    write_varint(&mut out, backs.len() as u64);
    let mut last = 0;
    for &back in backs {
        write_varint(&mut out, (back - last - 1) as u64);
        last = back;
    }
    out.extend_from_slice(inner);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    fn text(seed: u64, lines: usize) -> Vec<u8> {
        let mut state = seed;
        let mut out = Vec::new();
        for _ in 0..lines {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.extend_from_slice(format!("let value_{} = compute({}, {});\n", state >> 40, state >> 50, state % 977).as_bytes());
        }
        out
    }

    #[test]
    fn merge_names_both_parents() {
        let base = text(1, 400);
        let (head, tail) = base.split_at(base.len() / 2);
        let mut ours = head.to_vec();
        ours.extend_from_slice(&text(2, 30));
        ours.extend_from_slice(tail);
        let mut theirs = head.to_vec();
        theirs.extend_from_slice(tail);
        theirs.extend_from_slice(&text(3, 30));
        let mut merged = ours.clone();
        merged.extend_from_slice(&text(3, 30));
        let history = [Version::Data(&base), Version::Data(&theirs), Version::Data(&ours)];
        let delta = encode(&history, &merged, Options::default()).unwrap();
        assert!(is_layer(&delta), "the other parent is named");
        assert_eq!(refs(&delta).unwrap().0, [1, 2]);
        assert_eq!(decode(&history, &delta, usize::MAX).unwrap(), merged);
        let alone = crate::encode(&ours, &merged);
        assert!(delta.len() * 2 < alone.len(), "{} vs {}", delta.len(), alone.len());
        // Too short a history says how long it must be.
        assert_eq!(decode(&history[2..], &delta, usize::MAX), Err(Error::NeedsEarlier(2)));
        assert_eq!(crate::decode(&ours, &delta), Err(Error::NeedsEarlier(2)));
    }

    /// New data whose common prefix with the version before runs past it, or whose end is an
    /// earlier version's, decodes at every level.
    #[test]
    fn joined_bases_round_trip() {
        let old = text(4, 300);
        let mut before = old[..old.len() / 2].to_vec();
        before.extend_from_slice(&text(5, 40));
        let cases = [
            // Everything of the version before, then the earlier version's start.
            [&before[..], &old[..2000]].concat(),
            // The version before's start, an edit, then the earlier version's end.
            [&before[..3000], &text(6, 20), &old[old.len() / 2..]].concat(),
            // The earlier version with a few lines of the version before.
            [&old[..5000], &before[old.len() / 2..old.len() / 2 + 900], &old[5000..]].concat(),
        ];
        for new in &cases {
            let history = [Version::Data(&old), Version::Data(&before)];
            for level in 0..=5 {
                let delta = encode(&history, new, Options::level(level)).unwrap();
                assert_eq!(&decode(&history, &delta, usize::MAX).unwrap(), new, "level {level}");
            }
        }
    }

    #[test]
    fn any_mix_of_versions_and_deltas() {
        let v: Vec<Vec<u8>> = (0..8u64)
            .map(|k: u64| {
                let mut t = text(10, 300);
                // Each version changes a different part; version 6 brings back version 2's.
                let at = (if k == 6 { 2 } else { k as usize }) * 1000;
                t.splice(at..at + 200, text(20 + if k == 6 { 2 } else { k }, 5));
                t
            })
            .collect();
        let mut deltas = vec![Vec::new()];
        for k in 1..v.len() {
            let history: Vec<Version> = v[..k].iter().map(|d| Version::Data(d)).collect();
            deltas.push(encode(&history, &v[k], Options::default()).unwrap());
        }
        assert!(is_layer(&deltas[6]), "version 6 names version 2");
        // Every split into versions given whole and as deltas decodes every later version.
        for mask in 0u32..1 << 7 {
            let history: Vec<Version> = (0..7)
                .map(|k| if k > 0 && mask >> k & 1 == 1 { Version::Delta(&deltas[k]) } else { Version::Data(&v[k]) })
                .collect();
            assert_eq!(decode(&history, &deltas[7], usize::MAX).unwrap(), v[7], "mask {mask:b}");
            assert_eq!(decode(&history[..6], &deltas[6], usize::MAX).unwrap(), v[6], "mask {mask:b}");
        }
        // A plain delta is one after the version before.
        let plain = crate::encode(&v[6], &v[7]);
        let history = [Version::Data(&v[0]), Version::Delta(&deltas[1]), Version::Data(&v[6])];
        assert_eq!(decode(&history, &plain, usize::MAX).unwrap(), v[7]);
        // The versions' lengths from the deltas' headers.
        let history: Vec<Version> = (0..8).map(|k| if k == 0 { Version::Data(&v[0]) } else { Version::Delta(&deltas[k]) }).collect();
        assert_eq!(lengths(&history).unwrap(), v.iter().map(Vec::len).collect::<Vec<_>>());
    }

    #[test]
    fn look_back_is_bounded_by_bytes() {
        const MIB: usize = 1 << 20;
        assert_eq!(look_from(0, |_| 0), 0);
        assert_eq!(look_from(1, |_| MIB), 0);
        assert_eq!(look_from(40, |_| MIB), 40 - 17);
        // The version before is not counted; earlier ones while they total at most 1 GiB.
        assert_eq!(look_from(40, |k| if k == 39 { 4096 * MIB } else { 300 * MIB }), 36);
        assert_eq!(look_from(40, |k| [600 * MIB, 424 * MIB, 1][k % 3]), 37);
        assert_eq!(look_from(40, |_| 2048 * MIB), 39);
    }

    #[test]
    fn small_versions_find_earlier_ones() {
        let v: [&[u8]; 7] = [b"Hello", b"Hello World", b"Hello Wo", b"He", b"Hello World2", b"dlroW olleH", b"Hello"];
        let mut total = 0;
        for k in 1..v.len() {
            let history: Vec<Version> = v[..k].iter().map(|d| Version::Data(d)).collect();
            let delta = encode(&history, v[k], Options::default()).unwrap();
            assert_eq!(decode(&history, &delta, usize::MAX).unwrap(), v[k]);
            assert!(delta.len() <= crate::encode(v[k - 1], v[k]).len());
            total += delta.len();
        }
        // The last "Hello" is the first again: one byte.
        let history: Vec<Version> = v[..6].iter().map(|d| Version::Data(d)).collect();
        assert_eq!(encode(&history, v[6], Options::default()).unwrap(), [ref_byte(6)]);
        // "Hello World2" after "He" copies from "Hello World", the last "Hello" from an earlier one.
        let plain: usize = (1..v.len()).map(|k| crate::encode(v[k - 1], v[k]).len()).sum();
        assert!(total < plain, "{total} vs {plain}");
    }

    #[test]
    fn fingerprints_match_one_chain_of_hashes() {
        // The four-lane gear hash finds the cuts one chain over the whole data finds.
        fn reference_cuts(data: &[u8]) -> Vec<(usize, u64)> {
            let mut gear = [0u64; 256];
            let mut state = 0x9e37_79b9_7f4a_7c15u64;
            for g in &mut gear {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *g = state;
            }
            let mut hash = 0u64;
            let mut out = Vec::new();
            for (at, &byte) in data.iter().enumerate() {
                hash = (hash << 1).wrapping_add(gear[usize::from(byte)]);
                if hash >> 60 == 0 && at >= 16 {
                    let low = u64::from_le_bytes(data[at - 16..at - 8].try_into().unwrap());
                    let high = u64::from_le_bytes(data[at - 8..at].try_into().unwrap());
                    let f = (low.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ high).wrapping_mul(0xd6e8_feb8_6659_fd93);
                    out.push((at, f ^ (f >> 32)));
                }
            }
            out
        }
        fn reference(data: &[u8]) -> Vec<u64> {
            let mut out: Vec<u64> = reference_cuts(data).into_iter().map(|(_, f)| f).collect();
            out.sort_unstable();
            out.dedup();
            out
        }
        let data = text(9, 3000);
        for len in [0, 15, 16, 17, 100, 1023, 1024, 1025, 4 * 256 - 1, 4 * 256, 4 * 256 + 3, 5000, 70_001, data.len()] {
            let part = &data[..len];
            let mut distinct = Prints::of(part).distinct;
            distinct.sort_unstable();
            assert_eq!(distinct, reference(part), "length {len}");
            let mut distinct = known_new(part).0.distinct;
            distinct.sort_unstable();
            assert_eq!(distinct, reference(part), "length {len}");
        }
        // Earlier versions beside a new one and each beside the next: edited in place, by
        // insertions and deletions, cut, and unrelated; all its fingerprints wanted, or some.
        let new = text(10, 2000);
        let (Prints { distinct: prints, table }, known) = known_new(&new);
        let mut state = 5u64;
        let mut rand = move |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).unwrap() % n
        };
        let mut earlier = vec![new.clone(), new[..1000].to_vec(), new[500..].to_vec(), text(11, 2000), Vec::new(), new.clone()];
        for edits in [1, 3, 30, 300] {
            for kind in 0..3 {
                let mut v = earlier.last().unwrap().clone();
                for _ in 0..edits {
                    let at = rand(v.len() - 100);
                    let len = 1 + rand(80);
                    match kind {
                        0 => v[at..at + len].iter_mut().for_each(|b| *b = b'x'),
                        1 => drop(v.splice(at..at, text(rand(1000) as u64, 1 + rand(3)))),
                        _ => drop(v.drain(at..at + len)),
                    }
                }
                earlier.push(v);
            }
        }
        let held = |wanted: &[u64], data: &[u8]| -> Vec<bool> { wanted.iter().map(|f| reference(data).binary_search(f).is_ok()).collect() };
        for (i, data) in earlier.iter().enumerate() {
            assert_eq!(Known::beside(core::slice::from_ref(&known), data, &prints, &table, Keep::Anchors).0, held(&prints, data), "version {i}");
            // All its cuts: those of the new version's fingerprints (as their places), and the
            // others.
            let (_, all, others) = Known::beside(core::slice::from_ref(&known), data, &prints, &table, Keep::All);
            let mut cuts: Vec<(usize, u64)> = all.cuts.wanted.iter().map(|&(cut, j)| (cut, prints[j as usize])).chain(others).collect();
            cuts.sort_unstable();
            assert_eq!(cuts, reference_cuts(data), "version {i}");
        }
        // As the encoder looks: the fingerprints the version before lacks, wanted from the
        // others, each beside the one looked at before it.
        let before = &earlier[earlier.len() - 4];
        let (hit, last, _) = Known::beside(core::slice::from_ref(&known), before, &prints, &table, Keep::Anchors);
        let missing: Vec<u64> = prints.iter().zip(hit).filter_map(|(&f, hit)| (!hit).then_some(f)).collect();
        assert!(missing.len() > 100);
        let missing_table = Table::new(&missing);
        let mut chain = vec![known, last];
        for (i, data) in earlier.iter().enumerate() {
            let (hit, next, _) = Known::beside(&chain, data, &missing, &missing_table, Keep::Wanted);
            assert_eq!(hit, held(&missing, data), "version {i}");
            chain.push(next);
        }
    }

    #[test]
    fn chain_matches_whole_history_encoding() {
        let mut versions: Vec<Vec<u8>> = vec![text(40, 200)];
        for k in 1..30u64 {
            let mut t = versions[versions.len() - 1].clone();
            let at = (k as usize * 997) % (t.len() - 300);
            t.splice(at..at + 100, text(50 + k % 7, 3));
            if k % 9 == 0 {
                t = versions[k as usize - 5].clone(); // a revert
            }
            versions.push(t);
        }
        let mut writer = Chain::new(Options::default());
        let mut reader = Chain::new(Options::default());
        for k in 0..versions.len() {
            let history: Vec<Version> = versions[..k].iter().map(|d| Version::Data(d)).collect();
            let whole = encode(&history, &versions[k], Options::default()).unwrap();
            let delta = writer.push(&versions[k]);
            assert_eq!(delta, whole, "version {k}");
            assert_eq!(reader.read(&delta).unwrap(), versions[k], "version {k}");
            assert_eq!(decode(&history, &delta, usize::MAX).unwrap(), versions[k]);
        }
        // Continued after a history given as deltas.
        let mut deltas = Vec::new();
        let mut again = Chain::new(Options::default());
        for v in &versions[..20] {
            deltas.push(again.push(v));
        }
        let history: Vec<Version> = deltas.iter().map(|d| Version::Delta(d)).collect();
        let mut after = Chain::after(&history, Options::default()).unwrap();
        assert_eq!(after.push(&versions[20]), again.push(&versions[20]));
    }

    #[test]
    fn corrupt_headers_are_refused() {
        let v = text(5, 50);
        for delta in [vec![HISTORY_BYTE], vec![HISTORY_BYTE, 0], vec![HISTORY_BYTE, 5, 0], vec![HISTORY_BYTE, 1, 0, HISTORY_BYTE]] {
            assert!(decode(&[Version::Data(&v)], &delta, usize::MAX).is_err());
        }
        // A delta in the history whose own versions reach before its start.
        let far = [HISTORY_BYTE, 1, 4, 0b10];
        assert_eq!(
            decode(&[Version::Data(&v), Version::Delta(&far)], &crate::encode(&v, &v), usize::MAX),
            Err(Error::NeedsEarlier(6))
        );
    }
}
