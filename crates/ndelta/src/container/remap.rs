//! The expanded data, and the maps that renumber Java classes and DEX files of the base as the
//! new data numbers them.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// The base with the plain texts of its `streams` appended (taken out of them), and where
/// each one went, in memory of exactly its size (grown by doubling it was up to twice that: a
/// 47 MB tar.gz's 331 MB for 212).
pub(super) fn expanded(base: &[u8], streams: &mut [Stream]) -> (Vec<u8>, Vec<core::ops::Range<usize>>) {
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
pub(super) fn append_plain(out: &mut Vec<u8>, plain: Vec<u8>, total: usize) {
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

    pub(super) fn remap(&self, base: &[u8]) -> Vec<u8> {
        match self {
            Self::Dex(maps) => crate::dex::remap(base, maps),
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
