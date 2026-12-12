//! The expanded data, and the maps that renumber Java classes and DEX files of the base as the
//! new data numbers them.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// The base with the plain texts of its `streams` appended (taken out of them), and where
/// each one went, in memory of exactly its size (grown by doubling it was up to twice that: a
/// 47 MB tar.gz's 331 MB for 212). `None` where it is more than a `Vec` holds: the scan bounds
/// the plain texts alone, and on 32-bit targets a base and its texts past 2 GiB panicked with
/// "capacity overflow" (council round 14, Sol M1, Opus L2), or where the system does not give it.
pub(super) fn expanded(base: &[u8], streams: &mut [Stream]) -> Option<(Vec<u8>, Vec<core::ops::Range<usize>>)> {
    let total = streams.iter().try_fold(base.len(), |n, s| n.checked_add(s.plain.len())).filter(|&n| n <= isize::MAX.unsigned_abs())?;
    let mut out = base.to_vec();
    let ranges = streams
        .iter_mut()
        .map(|s| {
            let at = out.len();
            append_plain(&mut out, core::mem::take(&mut s.plain), total);
            at..out.len()
        })
        .collect();
    // Shorter where a text's room was not given (and it was left out).
    (out.len() == total).then_some((out, ranges))
}

/// Appends a stream's plain text to `out`, which will hold at most `total` bytes. Plain texts
/// can run to gigabytes: one larger than what is in `out` keeps its own memory, with `out`
/// moved in front of it, instead of being copied while both exist (a 1.7 GB kernel tar: 1.7 GB
/// less at the peak). Left out where its room is not given ([`make_room`]): `out` is then
/// shorter than its callers' total.
pub(super) fn append_plain(out: &mut Vec<u8>, plain: Vec<u8>, total: usize) {
    if plain.len() > out.len() {
        let mut whole = plain;
        if make_room(&mut whole, out.len(), total) {
            #[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
            whole.splice(0..0, out.iter().copied());
            *out = whole;
        }
    } else {
        append(out, &plain, total);
    }
}

/// The most the encoder's body holds: what a `Vec` holds.
pub(super) const BODY_MOST: usize = isize::MAX.unsigned_abs();

/// Appends `more` to `out` as [`append_plain`] makes room; left out where it is not given.
#[inline(never)]
pub(super) fn append(out: &mut Vec<u8>, more: &[u8], total: usize) {
    if make_room(out, more.len(), total) {
        #[allow(clippy::disallowed_methods)] // within the room just made
        out.extend_from_slice(more);
    }
}

/// Room in `v` for `more` bytes, made by doubling as `Vec` does but never past `total` bytes:
/// at every step no more than doubling makes, and none to spare at the end; where the allocator
/// refuses that, room for `more` alone (musl refuses 2 GiB less 4 KiB); whether there is room,
/// none where that is refused too (C22: no growth that cannot fail after one that did, which
/// aborted). `total` is at most what a `Vec` holds: doubling past 1 GiB asked for more on 32-bit
/// targets and panicked (the encoder's body, council round 14, Opus S1).
#[inline(never)]
fn make_room(v: &mut Vec<u8>, more: usize, total: usize) -> bool {
    let need = v.len().saturating_add(more);
    v.capacity() >= need || v.try_reserve_exact(v.capacity().saturating_mul(2).min(total).max(need) - v.len()).is_ok() || v.try_reserve_exact(more).is_ok()
}

/// The maps of one base stream in filters 4 and 5: its index, their kind and their bytes.
pub(crate) type RemapTable<'a> = (usize, u8, &'a [u8]);

/// Kinds of maps (0 and 2, DEX maps without an offset map, are retired: FORMAT.md).
pub(super) const CLASS_MAPS: u8 = 1;
/// DEX maps with an offset map (as filter [`crate::filter::DEX_OFFSETS`]).
pub(super) const DEX_OFFSET_MAPS: u8 = 3;

/// Maps of a base stream's references into the numbering of the new stream paired with it.
pub(super) enum Maps {
    Dex(crate::dex::Maps),
    Class(crate::jclass::Maps),
}

impl Maps {
    pub(super) fn kind(&self) -> u8 {
        match self {
            Self::Dex(_) => DEX_OFFSET_MAPS,
            Self::Class(_) => CLASS_MAPS,
        }
    }

    pub(super) fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Dex(maps) => crate::dex::write_maps(maps, out),
            Self::Class(maps) => crate::jclass::write_maps(maps, out),
        }
    }

    /// `base` remapped; empty where a DEX's walks pass their bound ([`crate::dex::remapped`]).
    pub(super) fn remap(&self, base: &[u8]) -> Vec<u8> {
        match self {
            Self::Dex(maps) => crate::dex::remapped(base, maps),
            Self::Class(maps) => crate::jclass::remap(base, maps),
        }
    }

    pub(super) fn remap_from(kind: u8, table: &[u8], base: &[u8], lim: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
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
pub(super) fn class_pairs(
    base: (&[&[u8]], &[Option<&[u8]>]),
    new: (&[&[u8]], &[Option<&[u8]>]),
    threads: usize,
) -> Vec<(usize, Maps)> {
    // Inserted one by one (the last of a name wins, as collecting would keep it): collecting
    // sorts them first, with a sort of its own (code size).
    let mut by_name: BTreeMap<&[u8], usize> = BTreeMap::new();
    for k in (0..base.0.len()).filter(|&k| crate::jclass::is_class(base.0[k])) {
        if let Some(name) = base.1[k] {
            #[allow(clippy::disallowed_methods)] // one a class of the base found, held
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
pub(super) fn dex_pairs(base_plains: &[&[u8]], new: &[&[u8]], threads: usize) -> Vec<DexPair> {
    let mut free: Vec<usize> = (0..base_plains.len())
        .filter(|&k| crate::dex::is_dex(base_plains[k]))
        .collect();
    let wanted: Vec<&[u8]> = new
        .iter()
        .copied()
        .filter(|p| crate::dex::is_dex(p))
        .collect();
    // Pairs weighed at most: past them (crafted APKs of many DEX files) none are remapped (C26,
    // sweep W125: each weighed all the free ones).
    if wanted.len().saturating_mul(free.len()) > 1 << 20 {
        return Vec::new();
    }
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
        #[allow(clippy::disallowed_methods)] // one a DEX stream of the new data paired: fewer than the streams found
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(plain: Vec<u8>) -> Stream {
        Stream { start: 0, len: 0, plain, kind: Kind::Deflate, name: None, pdf: false, scanned: 0..0 }
    }

    /// The expanded base: the base, then each plain text, in memory of exactly its size (one
    /// text longer than the rest moved in front of, the others appended).
    #[test]
    fn expanded_bases_are_their_base_and_texts() {
        let mut streams = [stream(vec![1; 10]), stream(vec![2; 300]), stream(vec![3; 5])];
        let (out, ranges) = expanded(&[0; 20], &mut streams).expect("small");
        assert_eq!((out.len(), out.capacity()), (335, 335));
        assert_eq!(ranges, [20..30, 30..330, 330..335]);
        assert!(out[..20].iter().all(|&b| b == 0) && out[20..30].iter().all(|&b| b == 1) && out[330..].iter().all(|&b| b == 3));
        assert!(streams.iter().all(|s| s.plain.is_empty()));
    }

    /// The encoder's body grows by its raw parts as `extend_from_slice` grew it (the same
    /// capacities: the same allocations on 64-bit targets).
    #[test]
    fn bodies_grow_as_extends() {
        let (mut body, mut by_extend) = (Vec::with_capacity(5), Vec::with_capacity(5));
        for (k, n) in [3usize, 4, 1, 40, 9, 200, 7, 1000, 0, 2000].into_iter().enumerate() {
            let more = vec![u8::try_from(k).unwrap_or(0); n];
            append(&mut body, &more, BODY_MOST);
            by_extend.extend_from_slice(&more);
            assert_eq!((&body, body.capacity()), (&by_extend, by_extend.capacity()), "after {n}");
        }
    }

    /// Room the system does not give is none, the body as it was: the room for the part alone
    /// was reserved infallibly after the doubled one failed, and aborted (C22).
    #[test]
    fn room_not_given_is_none() {
        let mut body = vec![7u8; 3];
        assert!(!make_room(&mut body, isize::MAX.unsigned_abs() - 8, BODY_MOST));
        assert_eq!(body, [7, 7, 7]);
    }

    /// A base and plain texts past what a `Vec` holds are not expanded (32-bit targets: 2 GiB;
    /// the reservation panicked with "capacity overflow", council round 14, Sol M1). Address
    /// space only: 2 GiB beside the other tests, so run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2 GiB of address space: run alone"]
    fn expanded_bases_past_what_a_vec_holds_are_refused() {
        let mut streams = [stream(vec![0; 1100 << 20]), stream(vec![0; 900 << 20])];
        assert!(expanded(&vec![0; 64 << 20], &mut streams).is_none());
    }

    /// The encoder's body grows past 1 GiB within what a `Vec` holds (32-bit targets: doubling
    /// asked for 2.2 GiB and panicked, council round 14, Opus S1). 1.7 GiB of address space,
    /// 0.6 GB written: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1.7 GiB of address space: run alone"]
    fn bodies_past_1_gib_grow_within_a_vec() {
        let mut body = vec![0; 1100 << 20];
        append_plain(&mut body, vec![1; 600 << 20], BODY_MOST);
        assert_eq!(body.len(), 1700 << 20);
        assert_eq!(body[(1700 << 20) - 1], 1);
    }
}
