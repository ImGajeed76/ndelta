//! Android DEX files: references are indices into sorted ID tables (strings, types, protos,
//! fields, methods), and inserting one entry shifts every index after it, in every
//! instruction and table that holds one. The encoder matches the entries of both versions by
//! content and sends, for each table, where each base entry went (runs of equal shifts, a few
//! hundred bytes); both sides then rewrite the base's references into the new version's
//! numbering, and the delta of the new file against that base finds code that only moved its
//! references unchanged.

use crate::prelude::*;

use alloc::collections::BTreeMap;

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
    Some(u32::from(u16::from_le_bytes(*data.get(i..)?.first_chunk()?)))
}

fn u32_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*data.get(i..)?.first_chunk()?))
}

fn at(data: &[u8], i: usize) -> Option<usize> {
    usize::try_from(u32_at(data, i)?).ok()
}

/// An unsigned LEB128 value at `i` (at most 5 bytes), and where it ends.
fn uleb(data: &[u8], mut i: usize) -> Option<(u32, usize)> {
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let b = *data.get(i)?;
        i += 1;
        value |= u32::from(b & 0x7f).checked_shl(shift).unwrap_or(0);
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

/// The type indices of the type list at `off` (none for 0).
fn type_list(data: &[u8], off: usize) -> Option<Vec<u32>> {
    if off == 0 {
        return Some(Vec::new());
    }
    let n = at(data, off)?;
    if off.checked_add(4)?.checked_add(n.checked_mul(2)?)? > data.len() {
        return None;
    }
    (0..n).map(|k| u16_at(data, off + 4 + 2 * k)).collect()
}

/// Content keys of every entry of each table, as needed to match them: a string's bytes; a
/// type's string; a proto's return and parameter types; a field's class, type and name; a
/// method's class, proto and name. References are indices of the same file.
struct Keys<'a> {
    strings: Vec<&'a [u8]>,
    types: Vec<u32>,
    protos: Vec<(u32, Vec<u32>)>,
    fields: Vec<[u32; 3]>,
    methods: Vec<[u32; 3]>,
}

impl<'a> Keys<'a> {
    fn read(data: &'a [u8], t: &Tables) -> Option<Self> {
        let strings = (0..t.counts[STRING])
            .map(|i| {
                let off = at(data, t.entry(STRING, i))?;
                let (_, start) = uleb(data, off)?;
                let len = data.get(start..)?.iter().position(|&b| b == 0)?;
                Some(&data[start..start + len])
            })
            .collect::<Option<Vec<_>>>()?;
        let types = (0..t.counts[TYPE])
            .map(|i| u32_at(data, t.entry(TYPE, i)))
            .collect::<Option<Vec<_>>>()?;
        let protos = (0..t.counts[PROTO])
            .map(|i| {
                let e = t.entry(PROTO, i);
                Some((u32_at(data, e + 4)?, type_list(data, at(data, e + 8)?)?))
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

/// Where each base entry of each table went in the new file (`None`: removed).
pub(crate) struct Maps([Vec<Option<u32>>; SPACES]);

impl Maps {
    /// Whether every base entry kept its index: remapping would change nothing.
    pub(crate) fn is_identity(&self) -> bool {
        self.0.iter().all(|map| {
            map.iter()
                .enumerate()
                .all(|(i, &m)| m.and_then(|m| usize::try_from(m).ok()) == Some(i))
        })
    }

    fn get(&self, space: usize, index: u32) -> Option<u32> {
        self.0[space].get(usize::try_from(index).ok()?).copied().flatten()
    }
}

/// The first index of each key.
#[allow(clippy::cast_possible_truncation)]
fn index<K: Ord>(keys: impl Iterator<Item = K>) -> BTreeMap<K, u32> {
    let mut map = BTreeMap::new();
    for (i, k) in keys.enumerate() {
        map.entry(k).or_insert(i as u32);
    }
    map
}

/// Matches the entries of the base's ID tables to the new file's, by content.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn maps(base: &[u8], new: &[u8]) -> Option<Maps> {
    let (tb, tn) = (Tables::read(base)?, Tables::read(new)?);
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
    let protos = index(kn.protos.iter().cloned());
    let pmap: Vec<Option<u32>> = kb
        .protos
        .iter()
        .map(|(ret, params)| {
            let params = params.iter().map(|&p| t(p)).collect::<Option<Vec<_>>>()?;
            protos.get(&(t(*ret)?, params)).copied()
        })
        .collect();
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
    Some(Maps([smap, tmap, pmap, fmap, mmap]))
}

/// Appends the maps: per table a varint count of runs, then per run a varint length and a
/// varint value, 0 for removed entries, else the zigzagged shift (new minus base index)
/// plus one.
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
}

/// Reads maps for `base`'s tables from `data`; their lengths must match the base's tables.
pub(crate) fn read_maps(data: &[u8], base: &[u8]) -> Result<Maps, Error> {
    let t = Tables::read(base).ok_or(Error::Corrupt)?;
    let mut pos = 0;
    let next = |pos: &mut usize| -> Result<u64, Error> {
        let (v, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
        *pos += used;
        Ok(v)
    };
    let mut maps: [Vec<Option<u32>>; SPACES] = Default::default();
    for (space, map) in maps.iter_mut().enumerate() {
        let runs = next(&mut pos)?;
        for _ in 0..runs {
            let len = usize::try_from(next(&mut pos)?).map_err(|_| Error::Corrupt)?;
            let v = next(&mut pos)?;
            if len > t.counts[space] - map.len() {
                return Err(Error::Corrupt);
            }
            for _ in 0..len {
                let i = i64::try_from(map.len()).map_err(|_| Error::Corrupt)?;
                map.push(match v {
                    0 => None,
                    v => {
                        let z = v - 1;
                        let shift = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                        Some(i.checked_add(shift).and_then(|j| u32::try_from(j).ok()).ok_or(Error::Corrupt)?)
                    }
                });
            }
        }
        if map.len() != t.counts[space] {
            return Err(Error::Corrupt);
        }
    }
    if pos != data.len() {
        return Err(Error::Corrupt);
    }
    Ok(Maps(maps))
}

/// Code units of each instruction by opcode (payloads apart).
const fn sizes() -> [u8; 256] {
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

const SIZES: [u8; 256] = sizes();

/// The table an instruction's index operand (at code unit 1) refers to, and whether it is
/// 32 bits wide.
const fn operand(op: u8) -> Option<(usize, bool)> {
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

/// The base with its references rewritten into the new file's numbering, where the maps
/// know them: instruction operands, the ID tables' own references, class definitions and
/// type lists. Fields of variable length (in class data, annotations, debug info) stay.
pub(crate) fn remap(base: &[u8], maps: &Maps) -> Vec<u8> {
    let mut out = base.to_vec();
    let Some(t) = Tables::read(base) else {
        return out;
    };
    let mut put = |space: usize, off: usize, wide: bool| {
        let old = if wide { u32_at(base, off) } else { u16_at(base, off) };
        let Some(new) = old.and_then(|old| maps.get(space, old)) else {
            return;
        };
        if wide {
            out[off..off + 4].copy_from_slice(&new.to_le_bytes());
        } else if let Ok(new) = u16::try_from(new) {
            out[off..off + 2].copy_from_slice(&new.to_le_bytes());
        }
    };
    let mut lists = Vec::new();
    for i in 0..t.counts[TYPE] {
        put(STRING, t.entry(TYPE, i), true);
    }
    for i in 0..t.counts[PROTO] {
        let e = t.entry(PROTO, i);
        put(STRING, e, true);
        put(TYPE, e + 4, true);
        lists.push(at(base, e + 8).unwrap_or(0));
    }
    for i in 0..t.counts[FIELD] {
        let e = t.entry(FIELD, i);
        put(TYPE, e, false);
        put(TYPE, e + 2, false);
        put(STRING, e + 4, true);
    }
    for i in 0..t.counts[METHOD] {
        let e = t.entry(METHOD, i);
        put(TYPE, e, false);
        put(PROTO, e + 2, false);
        put(STRING, e + 4, true);
    }
    let mut codes = Vec::new();
    for i in 0..t.classes {
        let e = t.classes_off + 32 * i;
        put(TYPE, e, true);
        if u32_at(base, e + 8) != Some(NO_INDEX) {
            put(TYPE, e + 8, true);
        }
        lists.push(at(base, e + 12).unwrap_or(0));
        if u32_at(base, e + 16) != Some(NO_INDEX) {
            put(STRING, e + 16, true);
        }
        if let Some(data) = at(base, e + 24).filter(|&d| d != 0) {
            class_code(base, data, &mut codes);
        }
    }
    lists.sort_unstable();
    lists.dedup();
    for list in lists.into_iter().filter(|&l| l != 0) {
        let n = at(base, list).unwrap_or(0);
        if list.saturating_add(4).saturating_add(n.saturating_mul(2)) <= base.len() {
            for k in 0..n {
                put(TYPE, list + 4 + 2 * k, false);
            }
        }
    }
    codes.sort_unstable();
    codes.dedup();
    for code in codes {
        instructions(base, code, |p, op| {
            if let Some((space, wide)) = operand(op) {
                put(space, p + 2, wide);
            }
        });
    }
    out
}

/// Adds the code item offsets of the class data at `off` to `codes`.
fn class_code(data: &[u8], off: usize, codes: &mut Vec<usize>) -> Option<()> {
    let mut i = off;
    let mut counts = [0u32; 4];
    for c in &mut counts {
        (*c, i) = uleb(data, i)?;
    }
    for _ in 0..u64::from(counts[0]) + u64::from(counts[1]) {
        (_, i) = uleb(data, i)?;
        (_, i) = uleb(data, i)?;
    }
    for _ in 0..u64::from(counts[2]) + u64::from(counts[3]) {
        (_, i) = uleb(data, i)?;
        (_, i) = uleb(data, i)?;
        let code;
        (code, i) = uleb(data, i)?;
        if code != 0 {
            codes.push(usize::try_from(code).ok()?);
        }
    }
    Some(())
}

/// Calls `f` with the position and opcode of each instruction of the code item at `off`,
/// skipping payloads.
fn instructions(data: &[u8], off: usize, mut f: impl FnMut(usize, u8)) {
    let Some(units) = at(data, off + 12) else {
        return;
    };
    let start = off + 16;
    let Some(end) = units
        .checked_mul(2)
        .and_then(|n| start.checked_add(n))
        .filter(|&end| end <= data.len())
    else {
        return;
    };
    let mut p = start;
    while p + 2 <= end {
        let op = data[p];
        let units = if op == 0 && (1..=3).contains(&data[p + 1]) {
            payload_units(data, p).unwrap_or(usize::MAX / 4)
        } else {
            f(p, op);
            usize::from(SIZES[usize::from(op)])
        };
        p = p.saturating_add(units.saturating_mul(2));
    }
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
