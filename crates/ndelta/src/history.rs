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

use crate::grow::{Full, Grow};
use crate::prelude::*;
use crate::{encode_one, parallel, read_varint, write_varint, Error, Options};
use alloc::borrow::Cow;
use crate::codec::{Output, Spare};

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

/// Keeps [`crate::Base`]'s methods to this crate: only it can make one, so callers outside cannot
/// call them (a sealed trait's methods are still callable through a `B: Base` bound).
#[derive(Clone, Copy, Debug)]
pub struct Token(pub(crate) ());
impl Sealed for [u8] {}
impl Sealed for [Version<'_>] {}

/// An earlier version of the data, as the caller has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version<'a> {
    /// The version itself.
    Data(&'a [u8]),
    /// A delta that rebuilds it from the versions before it.
    Delta(&'a [u8]),
}

/// How many of the last versions an encode after a history can use: the version before and
/// [`Options::history_window`] earlier ones (`usize::MAX`, the default: every version
/// given); [`crate::history_window`]. Each is rebuilt and fingerprinted, within
/// [`Options::history_bytes`].
pub(crate) const fn window(options: Options) -> usize {
    options.history_window.saturating_add(1)
}

/// The default of [`Options::history_bytes`]: bytes of earlier versions (beyond the one before)
/// the encoder looks at; the look-back ends before the version that would pass them, so versions
/// of huge files are rebuilt and held only within it.
pub(crate) const DEFAULT_HISTORY_BYTES: usize = 1 << 30;

/// The memory a kept version's buffer may have beyond its bytes ([`Chain::read_ref`]).
const PAGE: usize = 4096;

/// The default of [`Options::history_refs`]: versions a delta names at most beyond the one before
/// (each costs a little in every copy's distance from the others).
pub(crate) const DEFAULT_HISTORY_REFS: usize = 7;

/// Which earlier versions held a fingerprint before it was last not held ([`Entry::past`]): a
/// bit per version, as many as the type has (a `u64`: 64 versions for 8 bytes more an entry on
/// 64-bit targets, 32 instead of 24; a `u32` told 32 apart).
type Past = u64;

/// Versions [`Window`] tells apart: the latest and the [`Past`] bits' versions before a
/// fingerprint's last disappearance. A [`Chain`] keeping more versions picks with the full search
/// ([`picks`]), as [`encode`] does: the same delta, only slower.
const WINDOW_VERSIONS: usize = Past::BITS as usize + 1;

/// Fingerprints an earlier version must supply (missing from the version before) to be named.
const MIN_GAIN: usize = 2;

/// Whether `delta` names its versions (rather than being against the one before).
pub(crate) fn is_layer(delta: &[u8]) -> bool {
    delta.first().is_some_and(|&b| b == HISTORY_BYTE || is_ref(b))
}

/// Whether `delta`, with a check value or not, names earlier versions ([`is_layer`]).
fn names_versions(delta: &[u8]) -> bool {
    is_layer(crate::check::split(delta).map_or(delta, |(inner, _)| inner))
}

/// How far back the versions a delta was made against are (increasing, from 1), and the inner
/// delta: after the layer byte, a varint count and per version a varint gap (the first: how
/// far back less one; then the distance from the previous less one).
pub(crate) fn refs(delta: &[u8]) -> Result<(Vec<usize>, &[u8]), Error> {
    let delta = crate::check::split(delta)?.0;
    if !is_layer(delta) {
        return Ok((vec![1], delta));
    }
    if delta[0] != HISTORY_BYTE {
        // Its inner delta is any but another history layer or reference, as the layer's.
        if is_layer(&delta[1..]) {
            return Err(Error::Corrupt);
        }
        trace!("history reference", u64::from(delta[0] >> 3) + 2);
        return Ok((vec![usize::from(delta[0] >> 3) + 2], &delta[1..]));
    }
    trace!("tag", u64::from(HISTORY_BYTE));
    let (count, mut at) = read_varint(&delta[1..])?;
    at += 1;
    if count == 0 {
        return Err(Error::Corrupt);
    }
    // Each selector takes a byte at least: a count the bytes left cannot hold is cut short
    // (FORMAT.md, "Errors": a declared count against the bytes left, as soon as it is read).
    let count = usize::try_from(count).ok().filter(|&c| c <= delta.len() - at).ok_or(Error::Truncated)?;
    let mut next = || -> Result<usize, Error> {
        let (value, used) = read_varint(&delta[at..])?;
        at += used;
        usize::try_from(value).map_err(|_| Error::Corrupt)
    };
    // Too large where the count, up to the bytes left, is more than a `Vec` holds (32-bit
    // targets: 2^29 selectors of a 512 MiB delta panicked; council round 14, Neon L4).
    let mut back = crate::held(count)?;
    let mut last = 0usize;
    for _ in 0..count {
        last = last.checked_add(next()?).and_then(|v| v.checked_add(1)).ok_or(Error::Corrupt)?;
        #[allow(clippy::disallowed_methods)] // within its room: `count`, at most the bytes left (`held` above)
        back.push(last);
    }
    // One version just before (an ordinary delta) or 2-33 back (a reference byte) has a form of
    // its own (FORMAT.md, history layer).
    if let [..=33] = back[..] {
        return Err(Error::Corrupt);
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
#[allow(clippy::disallowed_methods)] // one a version of the caller's history
fn rebuild<'a>(
    history: &[Version<'a>],
    wanted: &[usize],
    (hold, limit): (&crate::sync::Hold<'_>, usize),
    spare: &mut Spare,
) -> Result<Vec<Option<Cow<'a, [u8]>>>, Error> {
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
    // Versions before the history that needed deltas reach: the count asked for is the most.
    let mut missing = 0;
    for k in (0..n).rev() {
        if let (true, Version::Delta(delta)) = (needed[k], history[k]) {
            // The first version's delta is against nothing (as `encode` writes it).
            if k == 0 && !names_versions(delta) {
                continue;
            }
            for back in refs(delta)?.0 {
                let Some(j) = k.checked_sub(back) else {
                    // Past the most a count holds (a reference of the delta's own): that most.
                    missing = missing.max((n - k).saturating_add(back));
                    continue;
                };
                needed[j] = true;
                last_use[j] = last_use[j].max(k);
                bases[k].push(j);
            }
        }
    }
    if missing > 0 {
        return Err(Error::NeedsEarlier(missing));
    }
    let mut out: Vec<Option<Cow<'a, [u8]>>> = (0..n).map(|_| None).collect();
    // The versions rebuilt are held until they are dropped; a delta against one of them has a
    // base the history made, one against the given versions alone the history's own.
    let (keep, made) = (hold.keeper().base_kept(true), hold.keeper());
    for k in 0..n {
        if !needed[k] {
            continue;
        }
        out[k] = Some(match history[k] {
            Version::Data(data) => Cow::Borrowed(data),
            Version::Delta(delta) => {
                let parts: Vec<&[u8]> = bases[k].iter().map(|&j| out[j].as_deref().expect("rebuilt before")).collect();
                // With a memory limit, the room the decode makes (its output's length) is held.
                let guess = if hold.limited() { 0 } else { version_len(&parts, delta, limit) };
                let mut version = Output::plain(spare.version(guess));
                let on = if bases[k].iter().any(|&j| matches!(history[j], Version::Delta(_))) { &made } else { &keep };
                decode_against(&parts, delta, on.lim(limit), &mut version, spare)?;
                Cow::Owned(version.buf)
            }
        });
        for &j in &bases[k] {
            if last_use[j] == k
                && let Some(Cow::Owned(buf)) = out[j].take()
            {
                // With a memory limit freed, as its room is given back (no pool to hold it).
                if hold.limited() {
                    let freed = crate::sync::room(buf.len());
                    drop(buf);
                    hold.give(freed);
                } else {
                    spare.give_version(buf);
                }
            }
        }
    }
    Ok(out)
}

/// The delta decoded against `parts` (its versions, nearest first) into `out`, and checked.
fn decode_against(parts: &[&[u8]], delta: &[u8], lim: crate::Lim<'_>, out: &mut Output, spare: &mut Spare) -> Result<(), Error> {
    let (delta, check) = crate::check::split(delta)?;
    decode_unchecked(parts, delta, lim, out, spare)?;
    crate::check::verify(check, &out.buf)
}

/// [`decode_against`] of a delta without a check value.
fn decode_unchecked(parts: &[&[u8]], delta: &[u8], lim: crate::Lim<'_>, out: &mut Output, spare: &mut Spare) -> Result<(), Error> {
    let (_, inner) = refs(delta)?;
    if let ([one], [first]) = (parts, delta)
        && is_ref(*first)
    {
        lim.output(one.len())?;
        out.buf.clear();
        #[allow(clippy::disallowed_methods)] // a version held, copied
        out.buf.extend_from_slice(one);
        return Ok(());
    }

    if let [one] = parts {
        crate::decode_one_into(one, inner, lim, out, spare)?;
        // A reference whose inner delta gives the version back is the reference byte alone
        // (no holes here: a reference needs two versions, holes one).
        if is_ref(delta[0]) && out.len() == out.buf.len() && out.buf[..] == one[..] {
            return Err(Error::Corrupt);
        }
        return Ok(());
    }
    // Aliased versions may add up past the address space or what a `Vec` holds (32-bit
    // targets: two of 1.1 GiB grew the join past it and panicked; council round 14 sweep): too
    // large.
    let len = parts.iter().try_fold(0usize, |a, p| a.checked_add(p.len())).filter(|&n| n <= isize::MAX.unsigned_abs()).ok_or(Error::TooLarge)?;
    // The versions joined.
    let hold = lim.hold(len)?;
    // Exactly where the version's room cannot be had (32-bit targets: joins past half of what a
    // `Vec` holds doubled past it; council round 15, Neon L2).
    let mut joined = if hold.limited() { Vec::new() } else { spare.version(len) };
    joined.try_reserve_exact(len).map_err(|_| Error::TooLarge)?;
    for part in parts {
        #[allow(clippy::disallowed_methods)] // within the room just made: the versions referenced
        joined.extend_from_slice(part);
    }
    let done = crate::decode_one_into(&joined, inner, hold.lim(lim.out), out, spare);
    if !hold.limited() {
        spare.give_version(joined);
    }
    done
}

/// The length of the version `delta` rebuilds from `parts`, as a core delta's header gives it
/// (at most `limit`); for other deltas, the longest part's.
fn version_len(parts: &[&[u8]], delta: &[u8], limit: usize) -> usize {
    let len = refs(delta)
        .ok()
        .filter(|(_, inner)| inner.first().is_some_and(|&b| crate::is_core(b)))
        .and_then(|(_, inner)| crate::core_len(parts.iter().fold(0usize, |a, p| a.saturating_add(p.len())), inner).ok());
    len.unwrap_or_else(|| parts.iter().map(|p| p.len()).max().unwrap_or(0)).min(limit)
}

/// The data `delta` rebuilds after `history`.
pub(crate) fn decode(history: &[Version], delta: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
    let mut out = Output::plain(Vec::new());
    decode_into(history, delta, lim, &mut out, &mut Spare::default())?;
    Ok(out.buf)
}

/// [`decode`] into `out`, with the memory `spare` kept from earlier decodes.
pub(crate) fn decode_into(history: &[Version], delta: &[u8], lim: crate::Lim<'_>, out: &mut Output, spare: &mut Spare) -> Result<(), Error> {
    let n = history.len();
    // A first version: its delta is against nothing (as `encode` writes it).
    let (inner, check) = crate::check::split(delta)?;
    if n == 0 && !is_layer(inner) {
        crate::decode_one_into(&[], inner, lim, out, spare)?;
        return crate::check::verify(check, &out.buf);
    }
    let (back, _) = refs(delta)?;
    // Too few versions: the count it needs, the furthest back it reaches (ascending).
    let wanted = back
        .iter()
        .map(|&b| n.checked_sub(b).ok_or(Error::NeedsEarlier(*back.last().unwrap_or(&b))))
        .collect::<Result<Vec<_>, _>>()?;
    let mut hold = lim.hold(0)?;
    let versions = rebuild(history, &wanted, (&hold, lim.out), spare);
    hold.base_kept(wanted.iter().all(|&j| matches!(history[j], Version::Data(_))));
    let done = versions.and_then(|versions| {
        let parts: Vec<&[u8]> = wanted.iter().map(|&j| versions[j].as_deref().expect("rebuilt")).collect();
        // An output with no memory of its own takes a version's that is done.
        if out.buf.capacity() == 0 && !hold.limited() {
            out.buf = spare.version(version_len(&parts, delta, lim.out));
        }
        decode_against(&parts, delta, hold.lim(lim.out), out, spare)
    });
    spare.drop_versions();
    done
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
    #[cfg(test)]
    fn of(data: &[u8]) -> Self {
        let mut list = Vec::with_capacity(data.len() / 16 + 1);
        for_each_print(data, |_, _, f| list.push(f));
        let (distinct, table, _) = Table::distinct(&list);
        Self { distinct, table }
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

/// An encoder's lent pool keeps the slots ([`crate::encode::give_vec`]).
impl Drop for Table {
    fn drop(&mut self) {
        crate::encode::give_vec(core::mem::take(&mut self.slots));
    }
}

impl Table {
    /// The table of `prints`; of equal ones the first. One past a run of [`crate::PROBES`]
    /// (crafted fingerprints of one slot) is not entered, as in [`Table::distinct`] (C26, sweep W140).
    fn new(prints: &[u64]) -> Self {
        let size = (prints.len() * 2).next_power_of_two().max(64);
        let mut table = Self { slots: crate::encode::filled(size, 0), shift: 64 - size.trailing_zeros() };
        for (i, &f) in prints.iter().enumerate() {
            let mut at = table.home(f);
            for _ in 0..crate::PROBES {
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
    #[allow(clippy::disallowed_methods)] // a cut of a version at most, those of `picks` and `Chain::push` within `MOST_CUTS`
    fn distinct(list: &[u64]) -> (Vec<u64>, Self, Vec<u32>) {
        let size = (list.len() * 2).next_power_of_two().max(64);
        let mut table = Self { slots: crate::encode::filled(size, 0), shift: 64 - size.trailing_zeros() };
        let mut prints = crate::encode::vec_for(list.len());
        let mut place = crate::encode::vec_for(list.len());
        place.extend(list.iter().map(|&f| {
            let mut at = table.home(f);
            for _ in 0..crate::PROBES {
                match table.slots[at] {
                    0 => break,
                    s if prints[s as usize - 1] == f => return s - 1,
                    _ => at = (at + 1) & (size - 1),
                }
            }
            // New, entered where the run ends within `PROBES`.
            prints.push(f);
            let place = u32::try_from(prints.len()).expect("fingerprints of at most 64 GiB");
            if table.slots[at] == 0 {
                table.slots[at] = place;
            }
            place - 1
        }));
        (prints, table, place)
    }

    /// The first slot `f` may be in: its top bits.
    #[allow(clippy::cast_possible_truncation)]
    const fn home(&self, f: u64) -> usize {
        (f >> self.shift) as usize
    }

    /// Where `f` is in `prints` (the list the table was made of), within [`crate::PROBES`].
    fn find(&self, prints: &[u64], f: u64) -> Option<usize> {
        let mut at = self.home(f);
        for _ in 0..crate::PROBES {
            match self.slots[at] {
                0 => return None,
                s if prints[s as usize - 1] == f => return Some(s as usize - 1),
                _ => at = (at + 1) & (self.slots.len() - 1),
            }
        }
        None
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

/// An encoder's lent pool keeps the wanted cuts ([`crate::encode::give_vec`]).
impl Drop for Cuts {
    fn drop(&mut self) {
        crate::encode::give_vec(core::mem::take(&mut self.wanted));
    }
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
#[allow(clippy::disallowed_methods)] // a cut of a version at most, those of `picks` within `MOST_CUTS` (32-bit targets)
fn known_new(new: &[u8]) -> (Prints, Known<'_>) {
    use crate::encode::{give_vec, vec_for};
    let (lanes, len) = lanes(new.len());
    // About one cut in 16 bytes.
    let mut lists: [Vec<(usize, u64)>; LANES] = core::array::from_fn(|lane| if lane < lanes { vec_for(len / 16) } else { Vec::new() });
    for_each_print(new, |lane, cut, f| lists[lane].push((cut, f)));
    let total = lists.iter().map(Vec::len).sum();
    let (mut cuts, mut list) = (vec_for(total), vec_for(total));
    for lane in &lists {
        cuts.extend(lane.iter().map(|&(cut, _)| cut));
        list.extend(lane.iter().map(|&(_, f)| f));
    }
    lists.into_iter().for_each(give_vec);
    let (distinct, table, place) = Table::distinct(&list);
    let mut wanted = vec_for(total);
    wanted.extend(cuts.iter().copied().zip(place.iter().copied()));
    give_vec(place);
    let (anchored, anchors): (Vec<usize>, Vec<u64>) = cuts.iter().zip(&list).filter(|&(_, &f)| is_anchor(f)).map(|(&cut, &f)| (cut, f)).unzip();
    give_vec(cuts);
    give_vec(list);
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
    #[allow(clippy::disallowed_methods)] // a cut of a version at most, those of `picks` within `MOST_CUTS` (32-bit targets)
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
            let (lanes, _) = lanes(end - at);
            cuts.clear();
            if lanes == 1 {
                prints_in(data, at, end, |_, q, f| cuts.push((q, f)));
            } else {
                lists.iter_mut().for_each(Vec::clear);
                prints_in(data, at, end, |lane, q, f| lists[lane].push((q, f)));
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

/// Calls `found` with the lane, each cut of `data` (see [`fingerprints`]) and its fingerprint:
/// in increasing order within each of the quarters hashed side by side (the lanes, see
/// [`lanes`]).
fn for_each_print(data: &[u8], found: impl FnMut(usize, usize, u64)) {
    prints_in(data, 0, data.len(), found);
}

/// [`for_each_print`] for the cuts of `data` at `from..to`.
fn prints_in(data: &[u8], from: usize, to: usize, mut found: impl FnMut(usize, usize, u64)) {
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
    // Rotated rather than shifted: within a stretch the top bit is still clear when it moves
    // (they are the same), and a rotate and a carry take one instruction less per byte.
    let shift_in = |cuts: u64, hash: u64| cuts.rotate_left(1).wrapping_add(u64::from(is_cut(hash)));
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
                    found(lane, cut, print(data, cut));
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
                found(LANES - 1, at, print(data, at));
            }
        }
    }
}

/// Where the versions the encoder looks at start among the last `n` (of lengths `len`): the
/// version before, and earlier ones nearest first, within the [`window`] of `options` and its
/// [`Options::history_bytes`] in all.
fn look_from(n: usize, len: impl Fn(usize) -> usize, options: Options) -> usize {
    let mut start = n.saturating_sub(1);
    let mut looked = 0usize;
    for k in (n.saturating_sub(window(options))..start).rev() {
        looked = looked.saturating_add(len(k));
        if looked > options.history_bytes {
            break;
        }
        start = k;
    }
    start
}

/// The length of each version of `history`: from the deltas' headers where given as deltas
/// (`None` where one does not tell).
#[allow(clippy::disallowed_methods)] // one a version of the history
fn lengths(history: &[Version]) -> Option<Vec<usize>> {
    let mut out: Vec<usize> = Vec::with_capacity(history.len());
    for (k, version) in history.iter().enumerate() {
        let len = match *version {
            Version::Data(data) => data.len(),
            // The first version's delta is against nothing (as `encode` writes it).
            Version::Delta(delta) if k == 0 && !names_versions(delta) => crate::decoded_len(0, delta).ok()?,
            Version::Delta(delta) => {
                let (backs, inner) = refs(delta).ok()?;
                // Declared lengths that do not add up in a `usize` tell nothing either.
                let bases = backs.iter().try_fold(0usize, |sum, &b| sum.checked_add(out[k.checked_sub(b)?]))?;
                if inner.is_empty() { bases } else { crate::inner_len(bases, inner).ok()? }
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
    let start = lengths(history).map_or(n.saturating_sub(window(options)), |len| look_from(n, |k| len[k], options));
    let wanted: Vec<usize> = (start..n).rev().collect();
    let versions = rebuild(history, &wanted, (&crate::Lim::none(usize::MAX).hold(0)?, usize::MAX), &mut Spare::default())?;
    let window: Vec<&[u8]> = wanted.iter().rev().map(|&k| versions[k].as_deref().expect("rebuilt")).collect();
    // The earlier versions are looked at once: the version before beside the new one, the
    // others each beside the next newer one.
    Ok(encode_window(&window, new, options, |before| picks(&window, before, new, options.history_refs)))
}

/// The most cuts [`picks`] and [`Chain::push`] take a version with: on 32-bit targets their
/// tables hold at most 64 bytes a cut in all (each a cut's place and fingerprint in lists that
/// double, and tables of them), within what a `Vec` holds and the address space has (a crafted
/// version with a cut a byte asked for its lists' doubling past 2 GiB, and 4 GiB in all; C22);
/// on 64-bit targets the tables number their fingerprints in 32 bits (a version of more than
/// 4 GiB with a cut a byte panicked; council round 16, Neon M4).
const MOST_CUTS: usize = if isize::MAX.unsigned_abs() / 64 < u32::MAX as usize { isize::MAX.unsigned_abs() / 64 } else { u32::MAX as usize };

// The largest of those tables, a cut's place and fingerprint a cut (16 bytes where `u64` is 8-byte
// aligned: wasm32, arm32), doubled, within what a `Vec` holds on every target.
const _: () = assert!(MOST_CUTS.saturating_mul(2 * size_of::<(usize, u64)>()) <= isize::MAX.unsigned_abs());

/// Whether `data` has at most `most` cuts: counted only where it is longer (a cut a byte at
/// most), and on 32-bit targets (and in the tests) only: on 64-bit ones a version past 4 GiB has
/// none counted (`false`).
fn cuts_within(data: &[u8], most: usize) -> bool {
    if data.len() <= most {
        return true;
    }
    if cfg!(all(target_pointer_width = "64", not(test))) {
        return false;
    }
    let mut cuts = 0usize;
    for_each_print(data, |_, _, _| cuts += 1);
    cuts <= most
}

/// The earlier versions of `window` (indices; the last is `before`) holding fingerprints of
/// `new` that `before` lacks, as [`pick`] chooses them.
fn picks(window: &[&[u8]], before: &[u8], new: &[u8], history_refs: usize) -> Picks {
    picks_within(window, before, new, history_refs, MOST_CUTS)
}

/// [`picks`], none where a version has more than `most` cuts.
#[allow(clippy::disallowed_methods)] // one a version of the window
fn picks_within(window: &[&[u8]], before: &[u8], new: &[u8], history_refs: usize, most: usize) -> Picks {
    if !cuts_within(new, most) || !window.iter().all(|v| cuts_within(v, most)) {
        return Picks { others: Vec::new(), missing: 0, supplied: 0 };
    }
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
    let picked = pick(&missing, candidates, history_refs);
    crate::encode::give_vec(prints.distinct);
    picked
}

/// Research: how far back each version is that `encode` would join (1 first, then the picked
/// earlier versions increasing), given the last versions whole (oldest first).
#[cfg(ndelta_research)]
#[doc(hidden)]
#[must_use]
pub fn research_backs(window: &[&[u8]], new: &[u8]) -> (Vec<usize>, usize, usize) {
    let n = window.len();
    let Some(&before) = window.last() else { return (Vec::new(), 0, 0) };
    let Picks { mut others, missing, supplied } = if n > 1 { picks(window, before, new, DEFAULT_HISTORY_REFS) } else { Picks { others: Vec::new(), missing: 0, supplied: 0 } };
    crate::sort_descending(&mut others);
    (core::iter::once(1).chain(others.iter().map(|&k| n - k)).collect(), missing, supplied)
}

/// Of the earlier versions (`candidates`, nearest first: index in the window and the places of
/// the `missing` fingerprints each holds), greedily the one that supplies most of what is
/// still missing, while one supplies at least [`MIN_GAIN`], at most `history_refs`. Candidates
/// are only looked at if that many are missing.
#[allow(clippy::disallowed_methods)] // one a version of the window, and a flag a fingerprint missing: a cut of a version at most, those of `picks` within `MOST_CUTS` (32-bit targets)
fn pick(missing: &[u64], candidates: impl Iterator<Item = (usize, Vec<u32>)>, history_refs: usize) -> Picks {
    let mut others = Vec::new();
    if missing.len() < MIN_GAIN {
        return Picks { others, missing: missing.len(), supplied: 0 };
    }
    let mut candidates: Vec<(usize, Vec<u32>)> = candidates.collect();
    let mut still = vec![true; missing.len()];
    while others.len() < history_refs {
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
    #[cfg_attr(not(ndelta_research), allow(dead_code))]
    missing: usize,
    #[cfg_attr(not(ndelta_research), allow(dead_code))]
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
    if options.history_refs == 0 {
        return encode_one(before, new, options);
    }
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
    crate::sort_descending(&mut others);
    let backs: Vec<usize> = core::iter::once(1).chain(others.iter().map(|&k| n - k)).collect();
    let joined = join(&versions, &backs, n);
    // Both at once, as the font and base64 layers do: each alone leaves threads idle on small
    // inputs.
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => encode_one(before, new, options),
        _ => encode_one(&joined, new, options),
    });
    crate::encode::give_vec(joined);
    let inner = both.pop().expect("two deltas");
    let alone = both.pop().expect("two deltas");
    let out = layered(&backs, &inner);
    if out.len() < alone.len() { out } else { alone }
}

/// A version history encoded or decoded one version at a time: keeps the versions the encoder
/// looks back at (by default every one, within 1 GiB beyond the latest: [`Options::history_window`],
/// [`Options::history_bytes`]) and their fingerprints, so
/// each step costs one delta, not a rebuild of the history. Its deltas are those
/// [`crate::encode`] makes after the same history. `Chain` is `Send` and `Sync`: pushes and
/// reads take `&mut self`, its accessors `&self`.
///
/// ```
/// let mut writer = ndelta::Chain::new(ndelta::Options::default());
/// let deltas: Vec<Vec<u8>> = ["Hello", "Hello World", "Hello"].iter().map(|v| writer.push(v.as_bytes())).collect();
/// let mut reader = ndelta::Chain::new(ndelta::Options::default());
/// for (delta, v) in deltas.iter().zip(["Hello", "Hello World", "Hello"]) {
///     assert_eq!(reader.read(delta, ndelta::DecodeOptions::default()).unwrap(), v.as_bytes());
/// }
/// ```
#[derive(Clone)]
pub struct Chain {
    options: Options,
    versions: alloc::collections::VecDeque<Vec<u8>>,
    /// The fingerprints of the versions kept, if counted ([`Chain::read`] and [`Chain::after`]
    /// leave them to the next push).
    prints: Option<Window>,
    /// What one read keeps for the next ([`crate::Decoder`]).
    spare: Spare,
}

/// Its options and how many versions it keeps: not their bytes.
impl core::fmt::Debug for Chain {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Chain").field("options", &self.options).field("versions", &self.versions.len()).finish_non_exhaustive()
    }
}

impl Chain {
    /// An empty history.
    #[must_use]
    pub fn new(options: Options) -> Self {
        Self { options, versions: alloc::collections::VecDeque::new(), prints: None, spare: Spare::default() }
    }

    /// The history `history` continued: its last versions are rebuilt once, the deltas among
    /// them decoded with `decode` (for histories from untrusted sources:
    /// [`crate::DecodeOptions::max_output`] and [`crate::DecodeOptions::max_memory`]).
    ///
    /// # Panics
    ///
    /// Never: every version it asks for is rebuilt.
    ///
    /// # Errors
    ///
    /// As [`crate::decode_with`], for the deltas in `history`.
    pub fn after(history: &[Version], options: Options, decode: crate::DecodeOptions) -> Result<Self, Error> {
        let n = history.len();
        let start = lengths(history).map_or(n.saturating_sub(window(options)), |len| look_from(n, |k| len[k], options));
        let wanted: Vec<usize> = (start..n).collect();
        let versions = decode.run(|lim| rebuild(history, &wanted, (&lim.hold(0)?, lim.out), &mut Spare::default()))?;
        let mut chain = Self::new(options);
        for k in wanted {
            chain.remember(versions[k].as_deref().expect("rebuilt").to_vec());
        }
        Ok(chain)
    }

    /// The delta of `new` after the versions so far; `new` becomes the latest.
    #[must_use]
    pub fn push(&mut self, new: &[u8]) -> Vec<u8> {
        let window: Vec<&[u8]> = self.versions.iter().map(|v| &v[..]).collect();
        if self.prints.is_none() {
            self.prints = Window::of_held(&window).ok().filter(|w| !w.over);
        }
        let mut changed = None;
        let held = self.prints.as_ref();
        let delta = encode_window(&window, new, self.options, |before| {
            let n = window.len();
            // Counts that cannot be held (32-bit targets): none picked; made again next time.
            let Some(held) = held else {
                return Picks { others: Vec::new(), missing: 0, supplied: 0 };
            };
            // More versions than the window tells apart: the full search, as `encode` makes it.
            if n > WINDOW_VERSIONS {
                return picks(&window, before, new, self.options.history_refs);
            }
            // The new version beside the version before: the missing fingerprints are those of
            // the cuts hashed where they differ that the version before lacks. None picked where
            // they cannot be held (32-bit targets; C20 sweep N7).
            let Some((added, removed)) = changed_cuts_held(before, new).ok() else {
                return Picks { others: Vec::new(), missing: 0, supplied: 0 };
            };
            // More than `MOST_CUTS` (as `picks`; council round 16, Neon M4: unchecked here).
            if added.len() > MOST_CUTS {
                changed = Some((added, removed));
                return Picks { others: Vec::new(), missing: 0, supplied: 0 };
            }
            let fresh: Vec<u64> = added.iter().filter(|&&(_, f)| !held.counted(f)).map(|&(_, f)| f).collect();
            let (missing, _, _) = Table::distinct(&fresh);
            changed = Some((added, removed));
            let stamp = |k: usize| held.now.saturating_sub(u32::try_from(n - 1 - k).unwrap_or(u32::MAX));
            let candidates = (0..n - 1)
                .rev()
                .filter(|&k| window[k] != before)
                .map(|k| (k, (0..).zip(&missing).filter_map(|(j, &f)| held.holds(f, stamp(k)).then_some(j)).collect()));
            pick(&missing, candidates, self.options.history_refs)
        });
        let cuts = changed.map_or_else(
            || match window.last() {
                Some(before) => changed_cuts_held(before, new),
                None => all_cuts_held(new).map(|cuts| (cuts, Vec::new())),
            },
            Ok,
        );
        // Cuts or counts that cannot be held (32-bit targets): the counts are made again next time.
        // Counts past one slot a byte of the versions are not kept either (64-bit targets too).
        let stepped = match (cuts, self.prints.as_mut()) {
            (Ok((added, removed)), Some(prints)) => {
                prints.most = window.iter().map(|v| v.len()).sum::<usize>().saturating_add(new.len()).max(64);
                prints.step_held(&removed, &added).is_ok() && !prints.over
            }
            _ => false,
        };
        if !stepped {
            self.prints = None;
        }
        self.remember(new.to_vec());
        crate::check::wrap(delta, new, self.options)
    }

    /// The version `delta` (made after the versions so far) rebuilds, decoded with `options`
    /// (for deltas from untrusted sources: [`crate::DecodeOptions::max_output`] and
    /// [`crate::DecodeOptions::max_memory`]); it becomes the latest. The chain keeps it, so this
    /// returns a copy; [`Chain::read_ref`] returns the kept version itself.
    ///
    /// # Errors
    ///
    /// As [`crate::decode_with`]; [`Error::NeedsEarlier`] for a delta reaching back past the
    /// versions kept.
    pub fn read(&mut self, delta: &[u8], options: crate::DecodeOptions) -> Result<Vec<u8>, Error> {
        self.read_ref(delta, options).map(<[u8]>::to_vec)
    }

    /// [`Chain::read`] without the copy: the version, as the chain keeps it (until it changes).
    ///
    /// ```
    /// let mut writer = ndelta::Chain::new(ndelta::Options::default());
    /// let delta = writer.push(b"Hello World");
    /// let mut reader = ndelta::Chain::new(ndelta::Options::default());
    /// assert_eq!(reader.read_ref(&delta, ndelta::DecodeOptions::default()).unwrap(), b"Hello World");
    /// assert_eq!(reader.latest(), Some(&b"Hello World"[..]));
    /// ```
    ///
    /// # Errors
    ///
    /// As [`Chain::read`].
    pub fn read_ref(&mut self, delta: &[u8], options: crate::DecodeOptions) -> Result<&[u8], Error> {
        let history: Vec<Version> = self.versions.iter().map(|v| Version::Data(v)).collect();
        let mut out = Output::plain(Vec::new());
        options.run(|lim| decode_into(&history, delta, lim, &mut out, &mut self.spare))?;
        drop(history);
        self.prints = None;
        // Kept in memory of its own size: the decoder's room can be larger (2 MiB more for large
        // outputs, for huge pages), which `history_bytes` would not count. Less than a page of
        // room left over is kept.
        let mut version = out.buf;
        if version.capacity() - version.len() > PAGE {
            version.shrink_to_fit();
        }
        self.remember(version);
        Ok(self.versions.back().map_or(&[], Vec::as_slice))
    }

    /// How many versions it keeps: the latest and the earlier ones the encoder looks back at
    /// ([`Options::history_window`], [`Options::history_bytes`]); 0 before the first push or read.
    #[must_use]
    pub fn len(&self) -> usize {
        self.versions.len()
    }

    /// Whether it keeps no version yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.versions.is_empty()
    }

    /// The latest version (the last pushed or read), if any.
    #[must_use]
    pub fn latest(&self) -> Option<&[u8]> {
        self.versions.back().map(Vec::as_slice)
    }

    /// The options it encodes with.
    #[must_use]
    pub const fn options(&self) -> Options {
        self.options
    }

    /// Keeps `version` as the latest, and of the others those the encoder looks at.
    #[allow(clippy::disallowed_methods)] // one a version kept, as `look_from` trims them
    fn remember(&mut self, version: Vec<u8>) {
        self.versions.push_back(version);
        let start = look_from(self.versions.len(), |k| self.versions[k].len(), self.options);
        self.versions.drain(..start);
    }
}

/// What a [`Chain`] knows of the fingerprints of the versions it keeps, from push to push: how
/// many cuts of the latest version have each, and which versions held it. Versions are stamped
/// 1, 2, ... as they come; the kept ones are the last few stamps. Each push changes it where
/// the new version differs from the one before ([`changed_cuts`]), not all over.
#[derive(Debug, Clone)]
struct Window {
    /// The latest version's stamp.
    now: u32,
    /// Open addressing by the fingerprints' top bits (as [`Table`]), at most half full; also
    /// fingerprints no version kept holds any more, until it is rebuilt.
    slots: Vec<Entry>,
    shift: u32,
    used: usize,
    /// The most slots: one a byte of the versions counted (32 bytes a byte). Data with a cut at
    /// every byte and distinct fingerprints took 4 to 8 slots a byte (130 bytes a byte held, 1 GB
    /// for two versions of 4 MiB; C22); real data has about one fingerprint in 16 bytes.
    most: usize,
    /// Whether a rebuild would have passed `most`: the counts are not whole, and not used.
    over: bool,
}

/// A fingerprint in [`Window`]: its cuts in the latest version, the stamp from which it has
/// been held (since it last was not), and, as of the stamp `died` from which it was last not
/// held, which of the [`Past`] bits' versions before held it (bit `i` for the version `died - 1 - i`).
/// `since` is 0 in a free slot.
const _: () = assert!(size_of::<Entry>() <= 32, "an entry of the window takes at most 32 bytes");

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    print: u64,
    count: u32,
    since: u32,
    died: u32,
    past: Past,
}

impl Window {
    /// The versions `window` (oldest first) counted, as if pushed one by one; [`Full`] where the
    /// table cannot be held (32-bit targets: 2^24 distinct fingerprints, 268 MB of text, asked for
    /// 2 GiB and panicked; C22).
    fn of_held(window: &[&[u8]]) -> Result<Self, Full> {
        let most = window.iter().map(|v| v.len()).sum::<usize>().max(64);
        let mut prints = Self { now: 0, slots: Vec::new(), shift: 64 - 6, used: 0, most, over: false };
        prints.slots.room_for(64)?;
        #[allow(clippy::disallowed_methods)] // within the room just made
        prints.slots.resize(64, Entry::default());
        let mut last = Vec::new();
        for v in window {
            // Versions whose cuts cannot be held (32-bit targets) and those after are not
            // counted: picks only weigh what is.
            let Some(cuts) = all_cuts_held(v).ok() else { break };
            prints.step_held(&last, &cuts)?;
            last = cuts;
        }
        Ok(prints)
    }

    /// [`Window::of_held`] where it is held, of any size (the tests).
    #[cfg(test)]
    fn of(window: &[&[u8]]) -> Self {
        let mut prints = Self::of_held(window).expect("held");
        assert!(!prints.over, "counts of real data within a slot a byte");
        prints.most = usize::MAX;
        prints
    }

    /// [`Window::step_held`] where it is held (the tests).
    #[cfg(test)]
    fn step(&mut self, removed: &[Cut], added: &[Cut]) {
        self.step_held(removed, added).expect("held");
    }

    /// The slot of `f`, or the free one it would take; none past a run of [`crate::PROBES`]
    /// (crafted fingerprints of one slot, each walking the run: C26). The counts are then not
    /// whole.
    fn slot(&self, f: u64) -> Option<usize> {
        let mask = self.slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut at = (f >> self.shift) as usize;
        for _ in 0..crate::PROBES {
            if self.slots[at].since == 0 || self.slots[at].print == f {
                return Some(at);
            }
            at = (at + 1) & mask;
        }
        None
    }

    /// Whether the latest version holds `f`.
    fn counted(&self, f: u64) -> bool {
        self.slot(f).is_some_and(|at| self.slots[at].count > 0)
    }

    /// Whether the version stamped `stamp` (one kept) held `f`.
    fn holds(&self, f: u64, stamp: u32) -> bool {
        let Some(at) = self.slot(f) else { return false };
        let e = self.slots[at];
        e.since != 0 && ((e.count > 0 && stamp >= e.since) || (stamp < e.died && e.died - stamp <= Past::BITS && e.past >> (e.died - stamp - 1) & 1 == 1))
    }

    /// The next version: of the latest's cuts, `removed` gone and `added` come; [`Full`] where the
    /// table cannot be held (it is then not whole: dropped).
    fn step_held(&mut self, removed: &[Cut], added: &[Cut]) -> Result<(), Full> {
        if self.over {
            return Ok(());
        }
        let now = self.now + 1;
        self.now = now;
        for &(_, f) in removed {
            let Some(at) = self.slot(f) else {
                self.over = true;
                return Ok(());
            };
            let e = &mut self.slots[at];
            debug_assert!(e.since != 0 && e.count > 0, "a fingerprint the latest version holds");
            e.count = e.count.saturating_sub(1);
            if e.count == 0 {
                let older = e.past.checked_shl(now - e.died).unwrap_or(0);
                e.past = older | Past::MAX.checked_shr(Past::BITS - (now - e.since).min(Past::BITS)).unwrap_or(0);
                e.died = now;
            }
        }
        for &(_, f) in added {
            let Some(mut at) = self.slot(f) else {
                self.over = true;
                return Ok(());
            };
            if self.slots[at].since == 0 {
                if (self.used + 1) * 2 > self.slots.len() {
                    let Some(again) = self.rebuild()?.then(|| self.slot(f)).flatten() else {
                        self.over = true;
                        return Ok(());
                    };
                    at = again;
                }
                self.slots[at] = Entry { print: f, ..Entry::default() };
                self.used += 1;
            }
            let e = &mut self.slots[at];
            if e.count == 0 {
                e.since = now;
            }
            e.count += 1;
        }
        Ok(())
    }

    /// The table again without the fingerprints no kept version holds, with room for as many
    /// again as it keeps; `false` (nothing changed) where that passes `most`, or (the counts not
    /// whole) where a run passes [`crate::PROBES`].
    fn rebuild(&mut self) -> Result<bool, Full> {
        let now = self.now;
        let kept: Vec<Entry> = crate::grow::collected(self.slots.iter().filter(|e| e.since != 0 && (e.count > 0 || now - e.died < Past::BITS && e.past != 0)).copied())?;
        let size = (kept.len() * 4).next_power_of_two().max(64);
        if size > self.most {
            return Ok(false);
        }
        let mut slots = crate::grow::with_room(size)?;
        #[allow(clippy::disallowed_methods)] // within the room just made
        slots.resize(size, Entry::default());
        self.slots = slots;
        self.shift = 64 - size.trailing_zeros();
        self.used = kept.len();
        for e in kept {
            let Some(at) = self.slot(e.print) else { return Ok(false) };
            self.slots[at] = e;
        }
        Ok(true)
    }
}

/// Where fingerprints first are among the cuts [`changed_cuts`] hashed since it last
/// realigned: open addressing by their top bits, at most half full, cleared slot by slot.
#[derive(Default)]
struct Places {
    /// Fingerprint and place plus one; 0 is a free slot.
    slots: Vec<(u64, usize)>,
    taken: Vec<usize>,
}

impl Places {
    fn clear(&mut self) {
        for &at in &self.taken {
            self.slots[at].1 = 0;
        }
        self.taken.clear();
    }

    /// The slot of `f` or the free one it would take; none past a run of [`crate::PROBES`]
    /// (crafted fingerprints of one slot, each walking the run: C26). A place not kept is not
    /// matched.
    fn slot(&self, f: u64) -> Option<usize> {
        let mask = self.slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut at = (f >> (64 - self.slots.len().trailing_zeros())) as usize;
        for _ in 0..crate::PROBES {
            if self.slots[at].1 == 0 || self.slots[at].0 == f {
                return Some(at);
            }
            at = (at + 1) & mask;
        }
        None
    }

    fn get(&self, f: u64) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        self.slots[self.slot(f)?].1.checked_sub(1)
    }

    /// Keeps `place` for `f` unless it has one; [`Full`] where it cannot be held (32-bit
    /// targets: a crafted stretch of 2^25 distinct fingerprints doubled the slots past 2 GiB).
    fn insert(&mut self, f: u64, place: usize) -> Result<(), Full> {
        if (self.taken.len() + 1) * 2 > self.slots.len() {
            let size = (self.slots.len() * 2).max(64);
            let mut slots = crate::grow::with_room(size)?;
            #[allow(clippy::disallowed_methods)] // within the room just made
            slots.resize(size, (0, 0));
            let old = core::mem::replace(&mut self.slots, slots);
            let taken = core::mem::take(&mut self.taken);
            self.taken.room_for(taken.len())?;
            for was in taken {
                let Some(at) = self.slot(old[was].0) else { continue };
                self.slots[at] = old[was];
                #[allow(clippy::disallowed_methods)] // within the room just made
                self.taken.push(at);
            }
        }
        if let Some(at) = self.slot(f)
            && self.slots[at].1 == 0
        {
            self.slots[at] = (f, place + 1);
            self.taken.grown(at)?;
        }
        Ok(())
    }
}

/// The cuts of `data` at `from..to` appended to `out`, increasing; [`Full`] where they cannot be
/// held (32-bit targets: 15 byte values cut every byte, and 128 MiB of one of them doubled the
/// cuts past what a `Vec` holds; C20 sweep N7). There the data is hashed in pieces, each with
/// room for a cut a byte first (the cuts are the same: a cut depends on the 64 bytes up to it).
#[allow(clippy::unnecessary_wraps)] // fallible on 32-bit targets
fn cuts_in(data: &[u8], from: usize, to: usize, out: &mut Vec<Cut>) -> Result<(), Full> {
    #[cfg(any(not(target_pointer_width = "64"), test))]
    {
        let mut at = from;
        while at < to {
            let end = to.min(at.saturating_add(CUT_PIECE));
            out.room_for(end - at)?;
            cuts_of(data, at, end, out);
            at = end;
        }
    }
    #[cfg(all(target_pointer_width = "64", not(test)))]
    cuts_of(data, from, to, out);
    Ok(())
}

/// Bytes [`cuts_in`] hashes at a time where its cuts may not be held.
#[cfg(any(not(target_pointer_width = "64"), test))]
const CUT_PIECE: usize = 1 << 20;

/// [`cuts_in`], the cuts' growth plain: on 64-bit targets, and within the room made on 32-bit
/// ones.
#[allow(clippy::disallowed_methods)] // see above; the lanes' lists hold a piece's at most
fn cuts_of(data: &[u8], from: usize, to: usize, out: &mut Vec<Cut>) {
    if from >= to {
        return;
    }
    let (lanes, _) = lanes(to - from);
    if lanes == 1 {
        prints_in(data, from, to, |_, q, f| out.push((q, f)));
        return;
    }
    let mut lists: [Vec<(usize, u64)>; LANES] = Default::default();
    prints_in(data, from, to, |lane, q, f| lists[lane].push((q, f)));
    for list in &lists {
        out.extend_from_slice(list);
    }
}

/// A cut and its fingerprint.
type Cut = (usize, u64);

/// [`all_cuts_held`] where they can be held.
#[cfg(test)]
fn all_cuts(data: &[u8]) -> Vec<Cut> {
    all_cuts_held(data).expect("cuts held")
}

/// All cuts of `data`, increasing; [`Full`] where they cannot be held ([`cuts_in`]).
fn all_cuts_held(data: &[u8]) -> Result<Vec<Cut>, Full> {
    // Fallibly: 16 bytes a cut on wasm32/arm32, past what a `Vec` holds from 2 GiB of data on
    // (council round 17, Neon L1).
    let mut out = crate::grow::with_room(data.len() / 16 + 1)?;
    cuts_in(data, 0, data.len(), &mut out)?;
    Ok(out)
}

/// The cuts of `new` and of `before` outside the stretches the two share (each side's
/// increasing): inside those, both sides' cuts are the same (a cut depends on the 64 bytes up
/// to it). They share their common start, and from a cut of either side whose 16 bytes and at
/// least [`MIN_RUN`] after match the other at a cut of the same fingerprint, or at the distance
/// they last matched at; both sides go forward only, hashed in pieces that double while none
/// is found.
#[cfg(test)]
fn changed_cuts(before: &[u8], new: &[u8]) -> (Vec<Cut>, Vec<Cut>) {
    changed_cuts_held(before, new).expect("cuts held")
}

/// [`changed_cuts`], [`Full`] where the cuts cannot be held ([`cuts_in`]).
fn changed_cuts_held(before: &[u8], new: &[u8]) -> Result<(Vec<Cut>, Vec<Cut>), Full> {
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    let mut i = common(new, before);
    let mut j = i;
    // How far `before` is ahead of `new` where they last matched.
    let mut ahead = 0isize;
    let (mut new_cuts, mut old_cuts) = (Vec::new(), Vec::new());
    let (mut new_at, mut old_at) = (Places::default(), Places::default());
    while i < new.len() && j < before.len() {
        new_cuts.clear();
        old_cuts.clear();
        new_at.clear();
        old_at.clear();
        let (mut ni, mut nj, mut piece) = (i, j, FIRST_PIECE);
        // From 16 before the cuts on, `new` and `before` match for at least MIN_RUN.
        let matched = |q: usize, x: usize| -> Option<usize> {
            (q >= 16 && (j.max(16)..=before.len()).contains(&x) && new[q - 16..q] == before[x - 16..x])
                .then(|| common(&new[q..], &before[x..]))
                .filter(|&run| run >= MIN_RUN)
        };
        let found = loop {
            let (ne, oe) = ((ni + piece).min(new.len()), (nj + piece).min(before.len()));
            let (n0, o0) = (new_cuts.len(), old_cuts.len());
            cuts_in(new, ni, ne, &mut new_cuts)?;
            cuts_in(before, nj, oe, &mut old_cuts)?;
            for &(x, f) in &old_cuts[o0..] {
                old_at.insert(f, x)?;
            }
            for &(q, f) in &new_cuts[n0..] {
                new_at.insert(f, q)?;
            }
            let from_new = new_cuts[n0..].iter().find_map(|&(q, f)| {
                q.checked_add_signed(ahead).into_iter().chain(old_at.get(f)).find_map(|x| matched(q, x).map(|run| (q, x, run)))
            });
            let found = from_new.or_else(|| old_cuts[o0..].iter().find_map(|&(x, f)| new_at.get(f).and_then(|q| matched(q, x).map(|run| (q, x, run)))));
            (ni, nj) = (ne, oe);
            if found.is_some() || (ne == new.len() && oe == before.len()) {
                break found;
            }
            piece = (piece * 2).min(1 << 16);
        };
        let Some((q, x, run)) = found else {
            added.grown_from(new_cuts.iter().copied())?;
            removed.grown_from(old_cuts.iter().copied())?;
            return Ok((added, removed));
        };
        // Cuts from 48 after the realigning ones on are shared: hashed up to there.
        for (data, cuts, hashed, from, out) in [(new, &mut new_cuts, ni, q + 48, &mut added), (before, &mut old_cuts, nj, x + 48, &mut removed)] {
            cuts_in(data, hashed, from, cuts)?;
            out.grown_from(cuts.iter().take_while(|&&(c, _)| c < from).copied())?;
        }
        ahead = x.wrapping_sub(q).cast_signed();
        (i, j) = (q + run, x + run);
    }
    cuts_in(new, i, new.len(), &mut added)?;
    cuts_in(before, j, before.len(), &mut removed)?;
    Ok((added, removed))
}

/// New data up to this size is encoded against each earlier version of the look-back alone and
/// against all of them joined, and the smallest delta kept: fingerprints of 16 bytes miss the
/// versions such small data shares (a 12-byte version that is an earlier one again), and each
/// encode takes microseconds.
const SMALL_TRY: usize = 4096;

/// The smallest delta of small `new` against the version before, each other distinct version of
/// `wanted` alone, the version before with those the fingerprints picked (`others`), or all of
/// them joined.
#[allow(clippy::disallowed_methods)] // one a version of the window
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
    if options.history_refs == 0 {
        return best;
    }
    for &k in &distinct[1..] {
        let delta = layered(&[n - k], &encode_one(data(k), new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    if !others.is_empty() {
        let mut picked = others.to_vec();
        crate::sort_descending(&mut picked);
        let backs: Vec<usize> = core::iter::once(1).chain(picked.iter().map(|&k| n - k)).collect();
        let delta = layered(&backs, &encode_joined(versions, &backs, new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    let cap = distinct.len().min(options.history_refs.saturating_add(1));
    if cap > 2 {
        let backs: Vec<usize> = distinct[..cap].iter().map(|&k| n - k).collect();
        let delta = layered(&backs, &encode_joined(versions, &backs, new, options));
        if delta.len() < best.len() {
            best = delta;
        }
    }
    best
}

/// The versions `backs` back (increasing) joined, nearest first.
#[allow(clippy::disallowed_methods)] // exactly the picked versions, held, copied
fn join(versions: &[Option<Cow<'_, [u8]>>], backs: &[usize], n: usize) -> Vec<u8> {
    let parts: Vec<&[u8]> = backs.iter().map(|&b| versions[n - b].as_deref().expect("rebuilt")).collect();
    let mut joined = crate::encode::vec_for(parts.iter().map(|p| p.len()).sum());
    for part in &parts {
        joined.extend_from_slice(part);
    }
    joined
}

/// [`encode_one`] after the versions `backs` back joined ([`join`]).
fn encode_joined(versions: &[Option<Cow<'_, [u8]>>], backs: &[usize], new: &[u8], options: Options) -> Vec<u8> {
    let joined = join(versions, backs, versions.len());
    let delta = encode_one(&joined, new, options);
    crate::encode::give_vec(joined);
    delta
}

/// The layer's header naming the versions `backs` back (increasing), then `inner`: one byte for
/// a single version 2-33 back, else the general header.
#[allow(clippy::disallowed_methods)] // a header of the versions named and the inner delta held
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
    /// The cuts' first room is made fallibly (council round 17, Neon L1: `with_capacity`, past what
    /// a `Vec` holds on wasm32/arm32 from 2 GiB of data on).
    /// Fingerprints of one slot are tabled in time linear in them (C26, sweep W140: a fingerprint
    /// is a hash of the 16 bytes before a cut, which crafted data chooses, and each walked the run
    /// of those before): one past a run of [`crate::PROBES`] is not entered, else as before.
    #[test]
    fn fingerprints_of_one_slot_are_tabled_in_linear_time() {
        let time = |n: u64| {
            let list: Vec<u64> = (1..=n).collect();
            let start = std::time::Instant::now();
            let (distinct, table, place) = Table::distinct(&list);
            let found = list.iter().filter(|&&f| table.find(&distinct, f).is_some()).count();
            let again = Table::new(&list);
            let elapsed = start.elapsed();
            assert_eq!((distinct.len(), place.len(), u64::from(place[place.len() - 1])), (n as usize, n as usize, n - 1));
            assert!(found >= 64 && again.find(&list, 1) == Some(0));
            elapsed
        };
        let (one, eight) = ((0..3).map(|_| time(4096)).min().unwrap(), (0..3).map(|_| time(32_768)).min().unwrap());
        // 32,768 insertions and lookups each walking the run of those before: 64 times the work of 4,096.
        assert!(eight.as_nanos() <= 24 * one.as_nanos() + 20_000_000, "{one:?} for 4,096, {eight:?} for 32,768");
    }

    /// Fingerprints of one slot are counted and placed in time linear in them (C26, as `Table`:
    /// the window's counts and the cuts' places walked the run of those before): past a run of
    /// [`crate::PROBES`] the counts are not used and the places not kept.
    #[test]
    fn counts_and_places_of_one_slot_take_linear_time() {
        let time = |n: usize| {
            let cuts: Vec<Cut> = (1..=n).map(|k| (k, k as u64)).collect();
            let start = std::time::Instant::now();
            let mut window = Window::of(&[]);
            window.step(&[], &cuts);
            let mut places = Places::default();
            for &(q, f) in &cuts {
                places.insert(f, q).unwrap();
            }
            assert_eq!(places.get(1), Some(1));
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(4096)).min().unwrap(), (0..3).map(|_| time(32_768)).min().unwrap());
        // 32,768 fingerprints each walking the run of those before: 64 times the work of 4,096.
        assert!(eight.as_nanos() <= 24 * one.as_nanos() + 20_000_000, "{one:?} for 4,096, {eight:?} for 32,768");
        let mut window = Window::of(&[]);
        window.step(&[], &[(1, 1), (2, 2)]);
        assert!(window.counted(2) && !window.over);
    }

    #[cfg(feature = "std")]
    #[test]
    fn the_cuts_first_room_is_fallible() {
        crate::grow::faults::fail(0);
        // No cuts: the room is the only growth.
        let cuts = all_cuts_held(b"");
        crate::grow::faults::fail(usize::MAX);
        assert!(cuts.is_err());
    }

    /// Versions joined past what a `Vec` holds are too large (32-bit targets: two of 1.1 GiB
    /// grew the join to 2.2 GiB and panicked with "capacity overflow"; council round 14 sweep).
    /// 2.2 GiB of address space: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2.2 GiB of address space: run alone"]
    fn versions_joined_past_what_a_vec_holds_are_too_large() {
        let (older, newer) = (alloc::vec![0u8; 1100 << 20], alloc::vec![0u8; 1100 << 20]);
        let delta = [HISTORY_BYTE, 2, 0, 0, 0x50, 0];
        let (mut out, mut spare) = (Output::plain(Vec::new()), Spare::default());
        let r = decode_unchecked(&[&newer, &older], &delta, crate::Lim::none(usize::MAX), &mut out, &mut spare);
        assert_eq!(r, Err(Error::TooLarge));
    }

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
        assert_eq!(decode(&history, &delta, crate::Lim::none(usize::MAX)).unwrap(), merged);
        let alone = crate::encode(&ours, &merged);
        assert!(delta.len() * 2 < alone.len(), "{} vs {}", delta.len(), alone.len());
        // Too short a history says how long it must be.
        assert_eq!(decode(&history[2..], &delta, crate::Lim::none(usize::MAX)), Err(Error::NeedsEarlier(2)));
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
                assert_eq!(&decode(&history, &delta, crate::Lim::none(usize::MAX)).unwrap(), new, "level {level}");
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
            assert_eq!(decode(&history, &deltas[7], crate::Lim::none(usize::MAX)).unwrap(), v[7], "mask {mask:b}");
            assert_eq!(decode(&history[..6], &deltas[6], crate::Lim::none(usize::MAX)).unwrap(), v[6], "mask {mask:b}");
        }
        // A plain delta is one after the version before.
        let plain = crate::encode(&v[6], &v[7]);
        let history = [Version::Data(&v[0]), Version::Delta(&deltas[1]), Version::Data(&v[6])];
        assert_eq!(decode(&history, &plain, crate::Lim::none(usize::MAX)).unwrap(), v[7]);
        // The versions' lengths from the deltas' headers.
        let history: Vec<Version> = (0..8).map(|k| if k == 0 { Version::Data(&v[0]) } else { Version::Delta(&deltas[k]) }).collect();
        assert_eq!(lengths(&history).unwrap(), v.iter().map(Vec::len).collect::<Vec<_>>());
    }

    /// Versions older than the window change nothing: a history and its last
    /// `history_window` versions give the same delta at every level, also histories shorter
    /// than it, where the new version brings back text of versions outside it (with a cap of 16
    /// earlier versions; without one, every version given is in the window).
    #[test]
    fn versions_before_the_window_change_nothing() {
        assert_eq!(window(Options::default()), usize::MAX);
        let capped = |level| Options::level(level).history_window(Some(16));
        let w = window(capped(3));
        let versions: Vec<Vec<u8>> = (0..w as u64 + 6)
            .map(|k| {
                let mut v = text(30, 120);
                v.splice(k as usize * 60..k as usize * 60 + 40, text(40 + k, 3));
                v
            })
            .collect();
        let mut new = versions[w + 5].clone();
        new.extend_from_slice(&versions[0][..2000]);
        new.extend_from_slice(&text(41, 4));
        for level in 0..=6 {
            let options = capped(level);
            assert_eq!(crate::history_window(options), w);
            for n in [1, 2, 7, w - 1, w, w + 1, w + 6] {
                let history: Vec<Version> = versions[..n].iter().map(|v| Version::Data(v)).collect();
                let recent = &history[n.saturating_sub(w)..];
                assert_eq!(encode(recent, &new, options).unwrap(), encode(&history, &new, options).unwrap(), "level {level}, {n} versions");
            }
        }
    }

    #[test]
    fn look_back_is_bounded_by_bytes() {
        const MIB: usize = 1 << 20;
        let d = Options::default();
        assert_eq!(look_from(0, |_| 0, d), 0);
        assert_eq!(look_from(1, |_| MIB, d), 0);
        // Every version given by default; the last 17 with a cap of 16 earlier ones.
        assert_eq!(look_from(40, |_| MIB, d), 0);
        assert_eq!(look_from(40, |_| MIB, d.history_window(Some(16))), 40 - 17);
        assert_eq!(look_from(40, |_| MIB, d.history_window(Some(0))), 39);
        // The version before is not counted; earlier ones while they total at most 1 GiB.
        assert_eq!(look_from(40, |k| if k == 39 { usize::MAX } else { 300 * MIB }, d), 36);
        assert_eq!(look_from(40, |k| [600 * MIB, 424 * MIB, 1][k % 3], d), 37);
        assert_eq!(look_from(40, |_| 2048 * MIB, d), 39);
        // Other byte limits, and none.
        assert_eq!(look_from(40, |_| 300 * MIB, d.history_bytes(Some(600 * MIB))), 37);
        assert_eq!(look_from(40, |_| 300 * MIB, d.history_bytes(Some(0))), 39);
        assert_eq!(look_from(40, |_| 2048 * MIB, d.history_bytes(None)), 0);
    }

    #[test]
    fn small_versions_find_earlier_ones() {
        let v: [&[u8]; 7] = [b"Hello", b"Hello World", b"Hello Wo", b"He", b"Hello World2", b"dlroW olleH", b"Hello"];
        let mut total = 0;
        for k in 1..v.len() {
            let history: Vec<Version> = v[..k].iter().map(|d| Version::Data(d)).collect();
            let delta = encode(&history, v[k], Options::default()).unwrap();
            assert_eq!(decode(&history, &delta, crate::Lim::none(usize::MAX)).unwrap(), v[k]);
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

    /// Each growth of a `Chain`'s pushes failed in turn, as on a 32-bit target out of room
    /// ([`crate::grow::faults`]): every delta still reads back (C21; C20 sweep N7: the
    /// fingerprint cuts, a cut a byte of some data).
    #[cfg(feature = "std")]
    #[test]
    fn failed_growths_give_chain_deltas_that_read_back() {
        use crate::grow::faults;
        let versions = [text(1, 2_000), text(2, 2_000), [vec![0x6e; 20_000], text(3, 1_000)].concat()];
        let options = Options::level(2).threads(1);
        let push_all = || {
            let mut chain = Chain::new(options);
            versions.iter().map(|v| chain.push(v)).collect::<Vec<_>>()
        };
        faults::fail(usize::MAX);
        let _ = push_all();
        let (growths, _) = faults::seen();
        assert!(growths > 0);
        for k in (0..growths).step_by(growths.div_ceil(40)) {
            faults::fail(k);
            let deltas = push_all();
            faults::fail(usize::MAX);
            let mut reader = Chain::new(options);
            for (delta, v) in deltas.iter().zip(&versions) {
                assert_eq!(reader.read(delta, crate::DecodeOptions::default()).as_deref(), Ok(&v[..]), "growth {k}");
            }
        }
    }

    /// One push of 2^27 + 64 Ki bytes of 0x6E (a cut a byte) to a `Chain`: its cuts cannot be held
    /// on 32-bit targets and it is coded without picks (they doubled to 2 GiB and panicked with
    /// "capacity overflow"; C20 sweep N7). Run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "128 MiB, 1 GiB of cuts before they stop: run alone"]
    fn cuts_past_what_a_vec_holds_are_not_made() {
        let data = vec![0x6e; (1 << 27) + (1 << 16)];
        let mut chain = Chain::new(Options::level(2).threads(1));
        let delta = chain.push(&data);
        assert_eq!(crate::decode(&[] as &[u8], &delta).map(|d| d.len()), Ok(data.len()));
    }

    /// `len` bytes with a cut at every byte, their fingerprints distinct: each byte the first from
    /// a pseudo-random one after which the gear hash is a cut.
    fn cut_every_byte(len: usize) -> Vec<u8> {
        let (mut hash, mut x) = (0u64, 0x2545_f491_4f6c_dd1du64);
        let mut data = Vec::with_capacity(len);
        while data.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut b = x.to_le_bytes()[0];
            while !is_cut(step(hash, b)) {
                b = b.wrapping_add(1);
            }
            hash = step(hash, b);
            data.push(b);
        }
        data
    }

    /// Crafted data cuts at every byte, with distinct fingerprints.
    #[test]
    fn crafted_data_cuts_at_every_byte() {
        let data = cut_every_byte(4096);
        let cuts = all_cuts(&data);
        assert!(cuts.len() >= 4096 - 64, "{} cuts", cuts.len());
        let mut prints: Vec<u64> = cuts.iter().map(|&(_, f)| f).collect();
        prints.sort_unstable();
        prints.dedup();
        assert!(prints.len() * 100 >= cuts.len() * 99, "{} distinct of {}", prints.len(), cuts.len());
    }

    /// A version with more cuts than `picks` takes picks none, and the delta reads back; with room
    /// for them, the same picks as before (C22).
    #[test]
    fn versions_past_the_most_cuts_pick_none() {
        let (a, b) = (text(1, 1_500), text(2, 1_500));
        let new = [&a[..10_000], &b[..10_000], &a[10_000..20_000]].concat();
        let window: [&[u8]; 3] = [&a, &b, &[b'x'; 100]];
        let picked = |most| picks_within(&window, window[2], &new, DEFAULT_HISTORY_REFS, most).others;
        assert_eq!(picked(MOST_CUTS), picks(&window, window[2], &new, DEFAULT_HISTORY_REFS).others);
        assert_ne!(picked(MOST_CUTS), []);
        assert_eq!(picked(100), []);
        let mut chain = Chain::new(Options::level(2).threads(1));
        let mut reader = Chain::new(Options::level(2).threads(1));
        for v in [&a[..], &b[..], &[b'x'; 100][..], &new[..]] {
            let delta = chain.push(v);
            assert_eq!(reader.read(&delta, crate::DecodeOptions::default()).as_deref(), Ok(v));
        }
    }

    /// Every growth of a `Chain`'s counts (`Window`) and of the cuts' places (`Places`) failed in
    /// turn, as on 32-bit targets out of room: `Full` (or fewer versions counted), never other
    /// counts or cuts; in a chain's pushes the counts are dropped, made again later, and every
    /// delta reads back (C22).
    #[cfg(feature = "std")]
    #[test]
    fn failed_count_growths_give_chain_deltas_that_read_back() {
        use crate::grow::faults;
        let crafted = cut_every_byte(3_000);
        let versions = [text(1, 2_000), crafted.clone(), [&crafted[..], &text(2, 1_000)[..]].concat(), text(1, 2_000)];
        let options = Options::level(1).threads(1);
        let push_all = || {
            let mut chain = Chain::new(options);
            versions.iter().map(|v| chain.push(v)).collect::<Vec<_>>()
        };
        // The counts and the places alone: each growth failed in turn is `Full`, never other
        // counts or cuts.
        let window: [&[u8]; 2] = [&versions[1], &versions[2]];
        faults::fail(usize::MAX);
        let counts = Window::of_held(&window).map(|w| w.used);
        let (growths, _) = faults::seen();
        for k in 0..growths {
            faults::fail(k);
            // A version whose cuts cannot be held is not counted, nor those after it.
            let got = Window::of_held(&window).map(|w| w.used);
            assert!(got == Err(Full) || got.is_ok_and(|used| counts.is_ok_and(|all| used < all)), "growth {k}: {got:?}");
        }
        faults::fail(usize::MAX);
        let cuts = changed_cuts_held(&versions[1], &versions[2]);
        let (growths, _) = faults::seen();
        for k in 0..growths {
            faults::fail(k);
            assert_eq!(changed_cuts_held(&versions[1], &versions[2]), Err(Full), "growth {k}");
        }
        faults::fail(usize::MAX);
        assert_eq!((Window::of_held(&window).map(|w| w.used), changed_cuts_held(&versions[1], &versions[2])), (counts, cuts));
        // A chain's pushes, growths spread over them.
        let clean = push_all();
        let (growths, _) = faults::seen();
        for k in (0..growths).step_by(growths.div_ceil(60)) {
            faults::fail(k);
            let deltas = push_all();
            faults::fail(usize::MAX);
            let mut reader = Chain::new(options);
            for (delta, v) in deltas.iter().zip(&versions) {
                assert_eq!(reader.read(delta, crate::DecodeOptions::default()).as_deref(), Ok(&v[..]), "growth {k}");
            }
        }
        assert_eq!(push_all(), clean);
    }

    /// A `Chain`'s counts of crafted data (a cut at every byte, distinct fingerprints) would take
    /// 4 to 8 slots of 32 bytes a byte: past one slot a byte they are dropped and no picks are made
    /// from them, and the deltas read back; real text's counts are kept (C22: 1 GB held for two
    /// versions of 4 MiB).
    #[test]
    fn counts_past_a_slot_a_byte_are_dropped() {
        let options = Options::level(1).threads(1);
        let crafted = cut_every_byte(1 << 16);
        let versions = [text(1, 2_000), crafted.clone(), [&crafted[..30_000], &text(2, 500)[..]].concat(), text(1, 2_100)];
        let mut chain = Chain::new(options);
        let mut reader = Chain::new(options);
        for (k, v) in versions.iter().enumerate() {
            let delta = chain.push(v);
            assert_eq!(reader.read(&delta, crate::DecodeOptions::default()).as_deref(), Ok(&v[..]), "version {k}");
            assert_eq!(chain.prints.is_some(), k == 0, "version {k}");
            if let Some(prints) = &chain.prints {
                assert!(prints.slots.len() <= prints.most, "version {k}");
            }
        }
        let mut chain = Chain::new(options);
        for k in 0..4 {
            std::hint::black_box(chain.push(&text(k, 2_000)));
            assert!(chain.prints.as_ref().is_some_and(|p| !p.over && p.slots.len() <= p.most), "text {k}");
        }
    }

    /// One push of 17 MB of crafted data, a cut at every byte with distinct fingerprints, to a
    /// `Chain`: its counts (32 bytes a slot, 4 slots a fingerprint) cannot be held on 32-bit
    /// targets and it is coded without them (they asked for 2 GiB and panicked with "capacity
    /// overflow"; C22). Run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "17 MB of crafted data, 2 GiB asked for before: run alone"]
    fn counts_past_what_a_vec_holds_are_not_made() {
        let data = cut_every_byte((1 << 24) + (1 << 20));
        let mut chain = Chain::new(Options::level(1).threads(1));
        let first = chain.push(&data);
        let second = chain.push(&data[1 << 20..]);
        let mut reader = Chain::new(Options::level(1).threads(1));
        assert_eq!(reader.read(&first, crate::DecodeOptions::default()).map(|d| d.len()), Ok(data.len()));
        assert_eq!(reader.read(&second, crate::DecodeOptions::default()).as_deref(), Ok(&data[1 << 20..]));
    }

    /// A history's new version of 140 MB of crafted data, a cut at every byte: its fingerprints'
    /// tables (64 bytes a cut in all) cannot be held on 32-bit targets and it is coded without
    /// picks (they asked for more than the address space before; C22). Run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "140 MB of crafted data, 4 GiB asked for before: run alone"]
    fn picks_past_what_the_address_space_holds_are_not_made() {
        let new = cut_every_byte(140 << 20);
        let history = [Version::Data(&new[..4096]), Version::Data(&new[4096..8192])];
        let delta = encode(&history, &new, Options::level(1).threads(1)).expect("encoded");
        let mut out = Output::plain(Vec::new());
        crate::DecodeOptions::default()
            .run(|lim| decode_into(&history, &delta, lim, &mut out, &mut Spare::default()))
            .expect("decoded");
        assert_eq!(out.buf.len(), new.len());
        assert_eq!(out.buf[..], new[..]);
    }

    #[test]
    fn window_counts_what_each_version_holds() {
        // Versions edited in place, by insertions, deletions, moved and repeated blocks,
        // reverted and replaced: after each step, the cuts `changed_cuts` finds are exactly
        // where the two versions' cuts differ, and the window knows which kept versions hold
        // each fingerprint.
        let mut state = 9u64;
        let mut rand = move |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).unwrap() % n.max(1)
        };
        let all = |data: &[u8]| -> Vec<u64> {
            let mut prints: Vec<u64> = all_cuts(data).into_iter().map(|(_, f)| f).collect();
            prints.sort_unstable();
            prints
        };
        let mut versions: Vec<Vec<u8>> = vec![text(60, 3000)];
        let mut window = Window::of(&[&versions[0]]);
        for step in 1..120usize {
            let last = versions.last().unwrap();
            let mut v = last.clone();
            match step % 9 {
                0 => v = versions[rand(versions.len())].clone(),
                1 => v = text(step as u64, 50 + rand(3000)),
                2 => v.truncate(rand(v.len())),
                _ => {
                    for _ in 0..=rand(if step % 5 == 0 { 40 } else { 3 }) {
                        let at = rand(v.len().saturating_sub(200));
                        let len = 1 + rand(150).min(v.len() - at);
                        match rand(5) {
                            0 => v[at..at + len].iter_mut().for_each(|b| *b = b'x'),
                            1 => drop(v.splice(at..at, text(rand(1000) as u64, 1 + rand(20)))),
                            2 => drop(v.drain(at..at + len)),
                            3 => {
                                let block: Vec<u8> = v.drain(at..at + len).collect();
                                let to = rand(v.len());
                                v.splice(to..to, block);
                            }
                            _ => {
                                let block = v[at..at + len].to_vec();
                                let to = rand(v.len());
                                v.splice(to..to, block);
                            }
                        }
                    }
                }
            }
            let (added, removed) = changed_cuts(last, &v);
            let mut before_cuts = all_cuts(last);
            let mut new_cuts = all_cuts(&v);
            // What both lose and gain beyond the stretches they share is the difference.
            let mut gone: Vec<u64> = removed.iter().map(|&(_, f)| f).collect();
            let mut come: Vec<u64> = added.iter().map(|&(_, f)| f).collect();
            assert!(added.windows(2).all(|w| w[0].0 < w[1].0) && removed.windows(2).all(|w| w[0].0 < w[1].0), "step {step}");
            before_cuts.retain(|c| !removed.contains(c));
            new_cuts.retain(|c| !added.contains(c));
            let mut kept_before: Vec<u64> = before_cuts.iter().map(|&(_, f)| f).collect();
            let mut kept_new: Vec<u64> = new_cuts.iter().map(|&(_, f)| f).collect();
            kept_before.sort_unstable();
            kept_new.sort_unstable();
            assert_eq!(kept_before, kept_new, "step {step}: the shared stretches' cuts");
            gone.sort_unstable();
            come.sort_unstable();
            window.step(&removed, &added);
            versions.push(v);
            let n = versions.len().min(WINDOW_VERSIONS);
            let kept = &versions[versions.len() - n..];
            let mut pool: Vec<u64> = kept.iter().flat_map(|v| all(v)).chain(gone).chain(come).collect();
            pool.sort_unstable();
            pool.dedup();
            for (k, v) in kept.iter().enumerate() {
                let stamp = window.now - u32::try_from(n - 1 - k).unwrap();
                let held = all(v);
                for &f in &pool {
                    assert_eq!(window.holds(f, stamp), held.binary_search(&f).is_ok(), "step {step}, version {k}");
                }
            }
            let latest = all(kept.last().unwrap());
            assert!(pool.iter().all(|&f| window.counted(f) == latest.binary_search(&f).is_ok()), "step {step}");
        }
    }

    /// `versions` versions of a text, each with its own few lines, and a new version made of the
    /// last one and the own lines of the versions `back` (each its own name to find).
    fn pulls_back(versions: usize, back: &[usize]) -> (Vec<Vec<u8>>, Vec<u8>) {
        let base = text(60, 150);
        let v: Vec<Vec<u8>> = (0..versions as u64)
            .map(|k| {
                let mut t = base.clone();
                t.extend_from_slice(&text(100 + k, 6));
                t
            })
            .collect();
        let mut new = v[versions - 1].clone();
        for &b in back {
            new.extend_from_slice(&text(100 + (versions - b) as u64, 6));
        }
        (v, new)
    }

    /// The versions a delta names (how far back each is), and that it decodes after them.
    fn named(history: &[Version], new: &[u8], options: Options) -> Vec<usize> {
        let delta = encode(history, new, options).unwrap();
        assert_eq!(decode(history, &delta, crate::Lim::none(usize::MAX)).unwrap(), new);
        if is_layer(&delta) { refs(&delta).unwrap().0 } else { std::vec![1] }
    }

    /// Every version given is considered by default: a version 25 back is named; a cap of 16
    /// leaves it out, `Some(0)` every one but the version before.
    #[test]
    fn history_window_caps_the_versions_considered() {
        let (v, new) = pulls_back(30, &[25]);
        let history: Vec<Version> = v.iter().map(|d| Version::Data(d)).collect();
        let d = Options::default();
        assert_eq!(named(&history, &new, d), [1, 25]);
        assert_eq!(named(&history, &new, d.history_window(None)), [1, 25]);
        assert_eq!(named(&history, &new, d.history_window(Some(24))), [1, 25]);
        assert_eq!(named(&history, &new, d.history_window(Some(23))), [1]);
        assert_eq!(named(&history, &new, d.history_window(Some(0))), [1]);
        assert_eq!(crate::history_window(d.history_window(Some(16))), 17);
        assert_eq!(crate::history_window(d), usize::MAX);
    }

    /// The bytes of earlier versions considered: by default 1 GiB, which these pass by far less;
    /// a smaller limit stops before the version 25 back, `None` has none.
    #[test]
    fn history_bytes_bounds_the_bytes_considered() {
        let (v, new) = pulls_back(30, &[25]);
        let history: Vec<Version> = v.iter().map(|d| Version::Data(d)).collect();
        let d = Options::default();
        // The earlier versions from 2 to 25 back (the version before is not counted).
        let reach: usize = v[30 - 25..30 - 1].iter().map(Vec::len).sum();
        assert_eq!(named(&history, &new, d.history_bytes(None)), [1, 25]);
        assert_eq!(named(&history, &new, d.history_bytes(Some(reach))), [1, 25]);
        assert_eq!(named(&history, &new, d.history_bytes(Some(reach - 1))), [1]);
        assert_eq!(named(&history, &new, d.history_bytes(Some(0))), [1]);
    }

    /// Versions named beyond the one before: 7 by default, as many as supply parts with `None`,
    /// none with `Some(0)` (the delta is against the version before).
    #[test]
    fn history_refs_bounds_the_versions_named() {
        let back = [2, 4, 6, 8, 10, 12, 14, 16, 18];
        let (v, new) = pulls_back(20, &back);
        let history: Vec<Version> = v.iter().map(|d| Version::Data(d)).collect();
        let d = Options::default();
        assert_eq!(named(&history, &new, d).len(), 1 + 7);
        let all = named(&history, &new, d.history_refs(None));
        assert_eq!(all[1..], back);
        assert_eq!(named(&history, &new, d.history_refs(Some(3))).len(), 1 + 3);
        assert_eq!(named(&history, &new, d.history_refs(Some(0))), [1]);
        assert_ne!(encode(&history, &new, d).unwrap(), encode(&history, &new, d.history_refs(None)).unwrap());
    }

    /// A chain keeping more versions than its fingerprint window tells apart picks with the full
    /// search: the same deltas as encoding after the whole history, a version 66 back named.
    #[test]
    fn long_chains_match_whole_history_encoding() {
        const { assert!(WINDOW_VERSIONS < 70) };
        let (v, new) = pulls_back(70, &[66]);
        let mut writer = Chain::new(Options::default());
        for (k, version) in v.iter().enumerate() {
            let history: Vec<Version> = v[..k].iter().map(|d| Version::Data(d)).collect();
            assert_eq!(writer.push(version), encode(&history, version, Options::default()).unwrap(), "version {k}");
        }
        let history: Vec<Version> = v.iter().map(|d| Version::Data(d)).collect();
        let delta = writer.push(&new);
        assert_eq!(delta, encode(&history, &new, Options::default()).unwrap());
        assert_eq!(refs(&delta).unwrap().0, [1, 66]);
    }

    /// A chain reading keeps what its limits allow, as one writing: a 40-version history written
    /// with no limits reads back through a chain with the defaults, a delta naming a version 30
    /// back included; a reader keeping only 16 earlier versions asks for that one.
    #[test]
    fn chains_read_what_their_limits_keep() {
        let (mut v, new) = pulls_back(40, &[30]);
        v.push(new);
        let unlimited = Options::default().history_window(None).history_bytes(None).history_refs(None);
        let mut writer = Chain::new(unlimited);
        let deltas: Vec<Vec<u8>> = v.iter().map(|version| writer.push(version)).collect();
        assert_eq!(refs(deltas.last().unwrap()).unwrap().0, [1, 30]);
        let mut reader = Chain::new(Options::default());
        for (delta, version) in deltas.iter().zip(&v) {
            assert_eq!(&reader.read(delta, crate::DecodeOptions::default()).unwrap(), version);
        }
        let mut short = Chain::new(Options::default().history_window(Some(16)));
        for delta in &deltas[..40] {
            short.read(delta, crate::DecodeOptions::default()).unwrap();
        }
        assert_eq!(short.read(&deltas[40], crate::DecodeOptions::default()), Err(Error::NeedsEarlier(30)));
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
            assert_eq!(reader.read(&delta, crate::DecodeOptions::default()).unwrap(), versions[k], "version {k}");
            assert_eq!(decode(&history, &delta, crate::Lim::none(usize::MAX)).unwrap(), versions[k]);
        }
        // Continued after a history given as deltas.
        let mut deltas = Vec::new();
        let mut again = Chain::new(Options::default());
        for v in &versions[..20] {
            deltas.push(again.push(v));
        }
        let history: Vec<Version> = deltas.iter().map(|d| Version::Delta(d)).collect();
        let mut after = Chain::after(&history, Options::default(), crate::DecodeOptions::default()).unwrap();
        assert_eq!(after.push(&versions[20]), again.push(&versions[20]));
    }

    #[test]
    fn corrupt_headers_are_refused() {
        let v = text(5, 50);
        for delta in [vec![HISTORY_BYTE], vec![HISTORY_BYTE, 0], vec![HISTORY_BYTE, 5, 0], vec![HISTORY_BYTE, 1, 0, HISTORY_BYTE]] {
            assert!(decode(&[Version::Data(&v)], &delta, crate::Lim::none(usize::MAX)).is_err());
        }
        // A delta in the history whose own versions reach before its start.
        let far = [HISTORY_BYTE, 2, 0, 3, 0b10];
        assert_eq!(
            decode(&[Version::Data(&v), Version::Delta(&far)], &crate::encode(&v, &v), crate::Lim::none(usize::MAX)),
            Err(Error::NeedsEarlier(6))
        );
    }

    /// `Options::history_refs(Some(0))` forbids naming earlier versions even on a revert or a
    /// small input (`<= SMALL_TRY`), and `Some(n)` bounds `small()`'s joined refs too (2-encoder #4).
    #[test]
    fn history_refs_is_honored_on_reverts_and_small_inputs() {
        // 1. Revert shortcut (8 KiB > SMALL_TRY): v2 == v0 must still decode against v1 alone.
        let v0 = text(11, 200);
        let v1 = text(22, 200);
        let history = [Version::Data(&v0), Version::Data(&v1)];
        let none = Options::default().history_refs(Some(0)).threads(1);
        let delta = encode(&history, &v0, none).unwrap();
        assert_eq!(crate::decode(&v1[..], &delta).unwrap(), v0, "encode revert must not ref v0");
        let mut chain = Chain::new(none);
        let _ = chain.push(&v0);
        let _ = chain.push(&v1);
        let chain_delta = chain.push(&v0);
        assert_eq!(chain_delta, delta);
        assert_eq!(crate::decode(&v1[..], &chain_delta).unwrap(), v0, "Chain revert must not ref v0");

        // 2. Small input (<= SMALL_TRY) mixing chunks of 4 distinct versions.
        let parts: Vec<Vec<u8>> = (0..4).map(|k| text(30 + k, 12)).collect();
        let small_new: Vec<u8> = parts.iter().flat_map(|p| p[..200].iter().copied()).collect();
        assert!(small_new.len() <= SMALL_TRY);
        let small_hist: Vec<Version> = parts.iter().map(|p| Version::Data(p)).collect();
        let d0 = encode(&small_hist, &small_new, none).unwrap();
        assert_eq!(crate::decode(&parts[3][..], &d0).unwrap(), small_new, "small with history_refs(Some(0))");
        for cap in [1usize, 2] {
            let d = encode(&small_hist, &small_new, Options::default().history_refs(Some(cap)).threads(1)).unwrap();
            assert_eq!(decode(&small_hist, &d, crate::Lim::none(usize::MAX)).unwrap(), small_new);
            if is_layer(&d) {
                let (backs, _) = refs(&d).unwrap();
                let earlier = backs.iter().filter(|&&b| b > 1).count();
                assert!(earlier <= cap, "history_refs(Some({cap})) named {earlier} earlier versions: {backs:?}");
            }
        }
    }

    /// The most cuts number their fingerprints in 32 bits on every target (a version of more than
    /// 4 GiB with a cut a byte panicked on 64-bit targets; council round 16, Neon M4), and a version
    /// no longer than them is not counted (a cut a byte at most).
    #[test]
    fn most_cuts_number_in_32_bits() {
        assert!(u32::try_from(MOST_CUTS).is_ok());
        let data = cut_every_byte(4096);
        assert!(cuts_within(&data, 4096) && !cuts_within(&data, 1000));
    }
}
