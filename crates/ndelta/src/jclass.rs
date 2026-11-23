//! Java class files: references are indices into the constant pool, whose order follows
//! where the compiler first needed each constant, so a changed method renumbers the pool
//! from there on and every reference to a later entry changes, in the pool itself, in the
//! bytecode and in the attributes. As for DEX files ([`crate::dex`]), the encoder matches
//! the pool entries of both versions by content and sends where each base entry went (runs
//! of equal shifts); both sides rewrite the base's references into the new numbering before
//! the delta, which then finds unchanged code unchanged.

use crate::prelude::*;

use alloc::collections::BTreeMap;

use crate::{Error, read_varint, write_varint};

const MAGIC: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];

/// Constant pool tags.
const UTF8: u8 = 1;
const INTEGER: u8 = 3;
const FLOAT: u8 = 4;
const LONG: u8 = 5;
const DOUBLE: u8 = 6;
const CLASS: u8 = 7;
const STRING: u8 = 8;
const FIELD_REF: u8 = 9;
const METHOD_REF: u8 = 10;
const INTERFACE_METHOD_REF: u8 = 11;
const NAME_AND_TYPE: u8 = 12;
const METHOD_HANDLE: u8 = 15;
const METHOD_TYPE: u8 = 16;
const DYNAMIC: u8 = 17;
const INVOKE_DYNAMIC: u8 = 18;
const MODULE: u8 = 19;
const PACKAGE: u8 = 20;

/// Nesting of annotation values the rewriting follows.
const MAX_DEPTH: usize = 32;

fn u16_at(data: &[u8], i: usize) -> Option<usize> {
    let b = data.get(i..i.checked_add(2)?)?;
    Some(usize::from(b[0]) << 8 | usize::from(b[1]))
}

fn u32_at(data: &[u8], i: usize) -> Option<usize> {
    let b = data.get(i..i.checked_add(4)?)?;
    usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok()
}

fn i32_at(data: &[u8], i: usize) -> Option<i32> {
    let b = data.get(i..i.checked_add(4)?)?;
    Some(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether `data` starts like a class file (not like a Mach-O universal binary, which shares
/// the magic number but has a small count where class files have their major version).
pub(crate) fn is_class(data: &[u8]) -> bool {
    data.len() >= 10 && data[..4] == MAGIC && u16_at(data, 6).is_some_and(|major| major >= 45)
}

/// Where each constant pool entry starts (by index; `usize::MAX` for index 0 and the slots
/// after longs and doubles), and where the pool ends.
struct Pool {
    offsets: Vec<usize>,
    end: usize,
}

const NONE: usize = usize::MAX;

impl Pool {
    fn read(data: &[u8]) -> Option<Self> {
        let count = u16_at(data, 8)?;
        let mut offsets = vec![NONE; count.max(1)];
        let mut i = 10;
        let mut k = 1;
        while k < count {
            let tag = *data.get(i)?;
            offsets[k] = i;
            let len = match tag {
                UTF8 => 3 + u16_at(data, i + 1)?,
                LONG | DOUBLE => 9,
                CLASS | STRING | METHOD_TYPE | MODULE | PACKAGE => 3,
                INTEGER | FLOAT | FIELD_REF | METHOD_REF | INTERFACE_METHOD_REF
                | NAME_AND_TYPE | DYNAMIC | INVOKE_DYNAMIC => 5,
                METHOD_HANDLE => 4,
                _ => return None,
            };
            if i + len > data.len() {
                return None;
            }
            i += len;
            k += if matches!(tag, LONG | DOUBLE) { 2 } else { 1 };
        }
        Some(Self { offsets, end: i })
    }

    fn count(&self) -> usize {
        self.offsets.len()
    }

    /// The tag and offset of entry `k`, if it is one.
    fn entry(&self, data: &[u8], k: usize) -> Option<(u8, usize)> {
        let off = *self.offsets.get(k)?;
        (off != NONE).then(|| (data[off], off))
    }

    /// The bytes of the UTF-8 entry `k`.
    fn utf8<'a>(&self, data: &'a [u8], k: usize) -> Option<&'a [u8]> {
        let (tag, off) = self.entry(data, k)?;
        if tag != UTF8 {
            return None;
        }
        data.get(off + 3..off + 3 + u16_at(data, off + 1)?)
    }

    /// The content of entry `k` that a matching entry of another pool shares: its tag, and
    /// its constants or the contents of the entries it names, `depth` levels down at most.
    fn key(&self, data: &[u8], k: usize, depth: usize, out: &mut Vec<u8>) -> Option<()> {
        let (tag, off) = self.entry(data, k)?;
        out.push(tag);
        let sub = |index: usize, want: &[u8], out: &mut Vec<u8>| -> Option<()> {
            let (t, _) = self.entry(data, index)?;
            if depth == 0 || !want.contains(&t) {
                return None;
            }
            let at = out.len();
            out.extend_from_slice(&[0; 4]);
            self.key(data, index, depth - 1, out)?;
            #[allow(clippy::cast_possible_truncation)]
            let len = (out.len() - at - 4) as u32;
            out[at..at + 4].copy_from_slice(&len.to_le_bytes());
            Some(())
        };
        match tag {
            UTF8 => out.extend_from_slice(self.utf8(data, k)?),
            INTEGER | FLOAT => out.extend_from_slice(data.get(off + 1..off + 5)?),
            LONG | DOUBLE => out.extend_from_slice(data.get(off + 1..off + 9)?),
            CLASS | STRING | METHOD_TYPE | MODULE | PACKAGE => {
                sub(u16_at(data, off + 1)?, &[UTF8], out)?;
            }
            NAME_AND_TYPE => {
                sub(u16_at(data, off + 1)?, &[UTF8], out)?;
                sub(u16_at(data, off + 3)?, &[UTF8], out)?;
            }
            FIELD_REF | METHOD_REF | INTERFACE_METHOD_REF => {
                sub(u16_at(data, off + 1)?, &[CLASS], out)?;
                sub(u16_at(data, off + 3)?, &[NAME_AND_TYPE], out)?;
            }
            METHOD_HANDLE => {
                out.push(*data.get(off + 1)?);
                sub(
                    u16_at(data, off + 2)?,
                    &[FIELD_REF, METHOD_REF, INTERFACE_METHOD_REF],
                    out,
                )?;
            }
            DYNAMIC | INVOKE_DYNAMIC => {
                // The bootstrap method's index into the class's own table, as it is.
                out.extend_from_slice(data.get(off + 1..off + 3)?);
                sub(u16_at(data, off + 3)?, &[NAME_AND_TYPE], out)?;
            }
            _ => return None,
        }
        Some(())
    }
}

/// Where each base pool entry went in the new file (`None`: no counterpart).
pub(crate) struct Maps(Vec<Option<u16>>);

impl Maps {
    /// Whether every base entry kept its index: remapping would change nothing.
    pub(crate) fn is_identity(&self) -> bool {
        self.0
            .iter()
            .enumerate()
            .all(|(i, &m)| m.is_none_or(|m| usize::from(m) == i))
    }
}

/// Matches the constant pool entries of `base` to those of `new` by content (the first new
/// entry with the same content).
pub(crate) fn maps(base: &[u8], new: &[u8]) -> Option<Maps> {
    let (pb, pn) = (Pool::read(base)?, Pool::read(new)?);
    let keys = |pool: &Pool, data: &[u8]| -> Vec<Option<Vec<u8>>> {
        (0..pool.count())
            .map(|k| {
                let mut key = Vec::new();
                pool.key(data, k, 3, &mut key).map(|()| key)
            })
            .collect()
    };
    let (kb, kn) = (keys(&pb, base), keys(&pn, new));
    let mut index: BTreeMap<&[u8], u16> = BTreeMap::new();
    for (k, key) in kn.iter().enumerate() {
        if let Some(key) = key {
            #[allow(clippy::cast_possible_truncation)]
            index.entry(key.as_slice()).or_insert(k as u16);
        }
    }
    Some(Maps(
        kb.iter()
            .map(|key| key.as_ref().and_then(|key| index.get(key.as_slice()).copied()))
            .collect(),
    ))
}

/// Appends the maps: a varint count of runs, then per run a varint length and a varint
/// value, 0 for entries without a counterpart, else the zigzagged shift (new minus base
/// index) plus one.
pub(crate) fn write_maps(maps: &Maps, out: &mut Vec<u8>) {
    let value = |(i, m): (usize, &Option<u16>)| {
        m.map_or(0, |m| {
            let shift = i64::from(m) - i64::try_from(i).unwrap_or(0);
            (((shift << 1) ^ (shift >> 63)).cast_unsigned()) + 1
        })
    };
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for v in maps.0.iter().enumerate().map(value) {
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

/// Reads maps for `base`'s constant pool from `data`: their runs must cover its count
/// exactly, and use up the bytes; as [`write_maps`] writes them (no run empty, none after one
/// of its value, 0 at slots that are no entry) and for maps that change an index.
pub(crate) fn read_maps(data: &[u8], base: &[u8]) -> Result<Maps, Error> {
    let pool = Pool::read(base).ok_or(Error::Corrupt)?;
    let count = pool.count();
    let mut pos = 0;
    let next = |pos: &mut usize| -> Result<u64, Error> {
        let (v, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
        *pos += used;
        Ok(v)
    };
    let mut map = Vec::with_capacity(count);
    let runs = next(&mut pos)?;
    let mut last = None;
    for _ in 0..runs {
        let len = usize::try_from(next(&mut pos)?).map_err(|_| Error::Corrupt)?;
        let v = next(&mut pos)?;
        // Runs as write_maps merges them: none empty, none after one of its value.
        if len == 0 || last == Some(v) || len > count - map.len() {
            return Err(Error::Corrupt);
        }
        last = Some(v);
        for _ in 0..len {
            // A slot that is no entry (index 0, after a long or double) has no key: 0.
            if v != 0 && pool.offsets[map.len()] == NONE {
                return Err(Error::Corrupt);
            }
            let i = i64::try_from(map.len()).map_err(|_| Error::Corrupt)?;
            map.push(match v {
                0 => None,
                v => {
                    let z = v - 1;
                    let shift = (z >> 1).cast_signed() ^ -((z & 1).cast_signed());
                    Some(i.checked_add(shift).and_then(|j| u16::try_from(j).ok()).ok_or(Error::Corrupt)?)
                }
            });
        }
    }
    if map.len() != count || pos != data.len() {
        return Err(Error::Corrupt);
    }
    // Maps that change no index are never written (class_pairs).
    let maps = Maps(map);
    if maps.is_identity() {
        return Err(Error::Corrupt);
    }
    Ok(maps)
}

/// Bytes of each instruction by opcode (0: variable or not an instruction).
const fn sizes() -> [u8; 256] {
    let mut s = [1u8; 256];
    let mut op = 0xca;
    while op < 256 {
        s[op] = 0;
        op += 1;
    }
    s[0x10] = 2;
    s[0x11] = 3;
    s[0x12] = 2;
    s[0x13] = 3;
    s[0x14] = 3;
    let mut op = 0x15;
    while op <= 0x19 {
        s[op] = 2;
        op += 1;
    }
    let mut op = 0x36;
    while op <= 0x3a {
        s[op] = 2;
        op += 1;
    }
    s[0x84] = 3;
    let mut op = 0x99;
    while op <= 0xa8 {
        s[op] = 3;
        op += 1;
    }
    s[0xa9] = 2;
    s[0xaa] = 0;
    s[0xab] = 0;
    let mut op = 0xb2;
    while op <= 0xb8 {
        s[op] = 3;
        op += 1;
    }
    s[0xb9] = 5;
    s[0xba] = 5;
    s[0xbb] = 3;
    s[0xbc] = 2;
    s[0xbd] = 3;
    s[0xc0] = 3;
    s[0xc1] = 3;
    s[0xc4] = 0;
    s[0xc5] = 4;
    s[0xc6] = 3;
    s[0xc7] = 3;
    s[0xc8] = 5;
    s[0xc9] = 5;
    s
}

const SIZES: [u8; 256] = sizes();

/// The rewriting of a base class file.
struct Remap<'a> {
    base: &'a [u8],
    out: Vec<u8>,
    map: &'a [Option<u16>],
    pool: Pool,
}

impl Remap<'_> {
    /// Rewrites the 16-bit index at `off`, if its entry has a counterpart.
    fn put(&mut self, off: usize) {
        if let Some(old) = u16_at(self.base, off)
            && let Some(&Some(new)) = self.map.get(old)
        {
            self.out[off..off + 2].copy_from_slice(&new.to_be_bytes());
        }
    }

    /// Rewrites the 8-bit index at `off` (of `ldc`), if its counterpart fits.
    fn put_u8(&mut self, off: usize) {
        if let Some(&old) = self.base.get(off)
            && let Some(&Some(new)) = self.map.get(usize::from(old))
            && let Ok(new) = u8::try_from(new)
        {
            self.out[off] = new;
        }
    }

    /// Rewrites `count` 16-bit indices from `off` on, `stride` bytes apart.
    fn put_list(&mut self, off: usize, count: usize, stride: usize, end: usize) -> Option<usize> {
        self.table(off, count, stride, &[0], end)
    }

    /// Rewrites the 16-bit indices at `fields` in each of `count` entries of `stride` bytes
    /// from `off` on; returns where the table ends.
    fn table(
        &mut self,
        off: usize,
        count: usize,
        stride: usize,
        fields: &[usize],
        end: usize,
    ) -> Option<usize> {
        let last = off.checked_add(count.checked_mul(stride)?)?;
        if last > end {
            return None;
        }
        for j in 0..count {
            for &f in fields {
                self.put(off + j * stride + f);
            }
        }
        Some(last)
    }

    fn pool_entries(&mut self) {
        for k in 1..self.pool.count() {
            let Some((tag, off)) = self.pool.entry(self.base, k) else {
                continue;
            };
            match tag {
                CLASS | STRING | METHOD_TYPE | MODULE | PACKAGE => self.put(off + 1),
                FIELD_REF | METHOD_REF | INTERFACE_METHOD_REF | NAME_AND_TYPE => {
                    self.put(off + 1);
                    self.put(off + 3);
                }
                METHOD_HANDLE => self.put(off + 2),
                DYNAMIC | INVOKE_DYNAMIC => self.put(off + 3),
                _ => {}
            }
        }
    }

    /// The class after its constant pool: header, fields, methods, attributes.
    fn class(&mut self) -> Option<()> {
        let end = self.base.len();
        let i = self.pool.end;
        self.put(i + 2);
        self.put(i + 4);
        let interfaces = u16_at(self.base, i + 6)?;
        let mut i = self.put_list(i + 8, interfaces, 2, end)?;
        for _ in 0..2 {
            let members = u16_at(self.base, i)?;
            i += 2;
            for _ in 0..members {
                self.put(i + 2);
                self.put(i + 4);
                i = self.attributes(i + 6, end, 0)?;
            }
        }
        self.attributes(i, end, 0)?;
        Some(())
    }

    /// The attribute table at `i` (ending by `end`); returns where it ends.
    fn attributes(&mut self, mut i: usize, end: usize, depth: usize) -> Option<usize> {
        let count = u16_at(self.base, i)?;
        i += 2;
        for _ in 0..count {
            let name = u16_at(self.base, i)?;
            let len = u32_at(self.base, i + 2)?;
            let body = i + 6;
            let next = body.checked_add(len).filter(|&n| n <= end)?;
            self.put(i);
            let kind = self.pool.utf8(self.base, name).unwrap_or_default().to_vec();
            // A malformed attribute is left as far as it goes.
            let _ = self.attribute(&kind, body, next, depth);
            i = next;
        }
        Some(i)
    }

    #[allow(clippy::too_many_lines)]
    fn attribute(&mut self, kind: &[u8], s: usize, e: usize, depth: usize) -> Option<()> {
        let base = self.base;
        match kind {
            b"Code" if depth == 0 => {
                let code_len = u32_at(base, s + 4)?;
                let code = s + 8;
                let code_end = code.checked_add(code_len).filter(|&c| c <= e)?;
                self.code(code, code_end);
                let handlers = u16_at(base, code_end)?;
                let mut i = code_end + 2;
                if i.checked_add(handlers * 8)? > e {
                    return None;
                }
                for _ in 0..handlers {
                    self.put(i + 6);
                    i += 8;
                }
                self.attributes(i, e, depth + 1)?;
            }
            b"ConstantValue" | b"Signature" | b"SourceFile" | b"NestHost" | b"ModuleMainClass" => {
                self.put(s);
            }
            b"Exceptions" | b"NestMembers" | b"PermittedSubclasses" | b"ModulePackages" => {
                self.put_list(s + 2, u16_at(base, s)?, 2, e)?;
            }
            b"InnerClasses" => {
                self.table(s + 2, u16_at(base, s)?, 8, &[0, 2, 4], e)?;
            }
            b"EnclosingMethod" => {
                self.put(s);
                self.put(s + 2);
            }
            b"LocalVariableTable" | b"LocalVariableTypeTable" => {
                self.table(s + 2, u16_at(base, s)?, 10, &[4, 6], e)?;
            }
            b"MethodParameters" => {
                let n = usize::from(*base.get(s)?);
                self.put_list(s + 1, n, 4, e)?;
            }
            b"BootstrapMethods" => {
                let n = u16_at(base, s)?;
                let mut i = s + 2;
                for _ in 0..n {
                    self.put(i);
                    let args = u16_at(base, i + 2)?;
                    i = self.put_list(i + 4, args, 2, e)?;
                }
            }
            b"Record" if depth == 0 => {
                let n = u16_at(base, s)?;
                let mut i = s + 2;
                for _ in 0..n {
                    self.put(i);
                    self.put(i + 2);
                    i = self.attributes(i + 4, e, depth + 1)?;
                }
            }
            b"StackMapTable" => self.stack_map(s, e)?,
            b"RuntimeVisibleAnnotations" | b"RuntimeInvisibleAnnotations" => {
                self.annotations(s, e)?;
            }
            b"RuntimeVisibleParameterAnnotations" | b"RuntimeInvisibleParameterAnnotations" => {
                let n = usize::from(*base.get(s)?);
                let mut i = s + 1;
                for _ in 0..n {
                    i = self.annotations(i, e)?;
                }
            }
            b"AnnotationDefault" => {
                self.element(s, e, 0)?;
            }
            b"RuntimeVisibleTypeAnnotations" | b"RuntimeInvisibleTypeAnnotations" => {
                self.type_annotations(s, e)?;
            }
            _ => {}
        }
        Some(())
    }

    /// The instructions from `start` to `end`.
    fn code(&mut self, start: usize, end: usize) {
        let base = self.base;
        let mut pc = start;
        while pc < end {
            let op = base[pc];
            let size = match op {
                0xaa | 0xab => {
                    let pad = 3 - (pc - start) % 4;
                    let p = pc + 1 + pad;
                    let n = if op == 0xaa {
                        i32_at(base, p + 4).zip(i32_at(base, p + 8)).and_then(|(low, high)| {
                            usize::try_from(i64::from(high) - i64::from(low) + 1).ok()
                        })
                        .map(|n| n.min(end).saturating_mul(4).saturating_add(12))
                    } else {
                        u32_at(base, p + 4).map(|n| n.min(end).saturating_mul(8).saturating_add(8))
                    };
                    let Some(n) = n else {
                        return;
                    };
                    n.saturating_add(1 + pad)
                }
                0xc4 => {
                    if base.get(pc + 1) == Some(&0x84) {
                        6
                    } else {
                        4
                    }
                }
                _ => usize::from(SIZES[usize::from(op)]),
            };
            if size == 0 || pc.saturating_add(size) > end {
                return;
            }
            match op {
                0x12 => self.put_u8(pc + 1),
                0x13 | 0x14 | 0xb2..=0xbb | 0xbd | 0xc0 | 0xc1 | 0xc5 => self.put(pc + 1),
                _ => {}
            }
            pc += size;
        }
    }

    fn stack_map(&mut self, s: usize, e: usize) -> Option<()> {
        let base = self.base;
        let n = u16_at(base, s)?;
        let mut p = s + 2;
        for _ in 0..n {
            if p >= e {
                return None;
            }
            let frame = base[p];
            p += 1;
            match frame {
                0..=63 => {}
                64..=127 => p = self.verification(p, e)?,
                247 => p = self.verification(p + 2, e)?,
                248..=251 => p += 2,
                252..=254 => {
                    p += 2;
                    for _ in 251..frame {
                        p = self.verification(p, e)?;
                    }
                }
                255 => {
                    p += 2;
                    for _ in 0..2 {
                        let count = u16_at(base, p)?;
                        p += 2;
                        for _ in 0..count {
                            p = self.verification(p, e)?;
                        }
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn verification(&mut self, p: usize, e: usize) -> Option<usize> {
        let tag = *self.base.get(p).filter(|_| p < e)?;
        match tag {
            0..=6 => Some(p + 1),
            7 => {
                self.put(p + 1);
                Some(p + 3)
            }
            8 => Some(p + 3),
            _ => None,
        }
    }

    fn annotations(&mut self, s: usize, e: usize) -> Option<usize> {
        let n = u16_at(self.base, s)?;
        let mut p = s + 2;
        for _ in 0..n {
            p = self.annotation(p, e, 0)?;
        }
        Some(p)
    }

    fn annotation(&mut self, p: usize, e: usize, depth: usize) -> Option<usize> {
        if p + 4 > e {
            return None;
        }
        self.put(p);
        let pairs = u16_at(self.base, p + 2)?;
        let mut p = p + 4;
        for _ in 0..pairs {
            self.put(p);
            p = self.element(p + 2, e, depth)?;
        }
        Some(p)
    }

    fn element(&mut self, p: usize, e: usize, depth: usize) -> Option<usize> {
        if depth > MAX_DEPTH || p + 3 > e {
            return None;
        }
        match self.base[p] {
            b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => {
                self.put(p + 1);
                Some(p + 3)
            }
            b'e' => {
                self.put(p + 1);
                self.put(p + 3);
                Some(p + 5)
            }
            b'@' => self.annotation(p + 1, e, depth + 1),
            b'[' => {
                let n = u16_at(self.base, p + 1)?;
                let mut q = p + 3;
                for _ in 0..n {
                    q = self.element(q, e, depth + 1)?;
                }
                Some(q)
            }
            _ => None,
        }
    }

    fn type_annotations(&mut self, s: usize, e: usize) -> Option<()> {
        let base = self.base;
        let n = u16_at(base, s)?;
        let mut p = s + 2;
        for _ in 0..n {
            let target = *base.get(p).filter(|_| p < e)?;
            p += 1;
            p += match target {
                0x00 | 0x01 | 0x16 => 1,
                0x10..=0x12 | 0x17 | 0x42..=0x46 => 2,
                0x13..=0x15 => 0,
                0x40 | 0x41 => 2 + 6 * u16_at(base, p)?,
                0x47..=0x4b => 3,
                _ => return None,
            };
            let path = usize::from(*base.get(p).filter(|_| p < e)?);
            p += 1 + 2 * path;
            p = self.annotation(p, e, 0)?;
        }
        Some(())
    }
}

/// The base class file with its constant pool references rewritten into the new file's
/// numbering, where the maps know them (the same length; malformed parts stay as they are).
pub(crate) fn remap(base: &[u8], maps: &Maps) -> Vec<u8> {
    let out = base.to_vec();
    let Some(pool) = Pool::read(base) else {
        return out;
    };
    let mut r = Remap {
        base,
        out,
        map: &maps.0,
        pool,
    };
    r.pool_entries();
    let _ = r.class();
    r.out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Class maps as `write_maps` writes them: no empty run, no run after one of its value, 0 at
    /// the slots that are no pool entry (index 0, after a long), and a change to some index;
    /// others are corrupt. Never written by the encoder: `write_maps` merges runs, `maps` gives
    /// slots without an entry no key, `class_pairs` drops identity maps. Clean-room/REVIEW5 row 21.
    #[test]
    fn class_maps_are_as_written() {
        // Pool count 3: index 0, then UTF-8 entries "A" and "B".
        let base = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x34, 0, 3, 1, 0, 1, b'A', 1, 0, 1, b'B'];
        let read = |table: &[u8]| read_maps(table, &base).map(|m| m.0);
        assert_eq!(read(&[2, 1, 0, 2, 3]), Ok(vec![None, Some(2), Some(3)]));
        // Values 0 and 1 at an entry both leave it as it is (the encoder writes both).
        assert_eq!(read(&[3, 1, 0, 1, 1, 1, 3]), Ok(vec![None, Some(1), Some(3)]));
        assert_eq!(read(&[2, 2, 0, 1, 3]), Ok(vec![None, None, Some(3)]));
        let mut table = Vec::new();
        write_maps(&Maps(vec![None, Some(2), Some(3)]), &mut table);
        assert_eq!(table, [2, 1, 0, 2, 3]);
        for bad in [
            // An empty run first; two runs of value 3; index 0 mapped; maps changing nothing.
            &[3, 0, 5, 1, 0, 2, 3][..],
            &[3, 1, 0, 1, 3, 1, 3],
            &[2, 1, 1, 2, 3],
            &[2, 1, 0, 2, 1],
            &[1, 3, 0],
        ] {
            assert_eq!(read(bad), Err(Error::Corrupt), "{bad:x?}");
        }
        // Pool count 4: index 0, a long (two slots), "A".
        let long = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x34, 0, 4, 5, 0, 0, 0, 0, 0, 0, 0, 7, 1, 0, 1, b'A'];
        assert_eq!(read_maps(&[4, 1, 0, 1, 3, 1, 0, 1, 3], &long).map(|m| m.0), Ok(vec![None, Some(2), None, Some(4)]));
        assert_eq!(read_maps(&[3, 1, 0, 2, 3, 1, 5], &long).map(|m| m.0), Err(Error::Corrupt));
        assert_eq!(read_maps(&[2, 1, 0, 3, 3], &long).map(|m| m.0), Err(Error::Corrupt));
    }
}
