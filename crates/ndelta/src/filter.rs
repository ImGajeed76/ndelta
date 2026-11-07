//! Filtered deltas: base and new rewritten into a form that diffs better, and back.
//!
//! The ARM64 filter: branch and ADRP targets made absolute before diffing.
//!
//! In ARM64 code, a BL instruction holds the distance to its target in words and an ADRP the
//! distance to its target's page. When code moves, every call across the move changes, and a
//! moved function's calls no longer match their old bytes, so the parse breaks its copies at
//! each of them. Rewriting the fields as absolute targets (as xz's ARM64 filter does) makes
//! the calls of a moved function match again, at the price of calls whose callee moved while
//! they did not. The encoder of the higher levels codes both ways and keeps the smaller. The
//! decoder applies the filter to the base, decodes the inner delta against it and undoes the
//! filter on the result.

use crate::prelude::*;

use crate::Error;

/// First byte of a filtered delta; the filter, then an ordinary delta follow.
pub(crate) const FILTER_BYTE: u8 = 0x20;
/// The ARM64 filter.
pub(crate) const ARM64: u64 = 1;
/// The filter of the exception table of x86-64 Windows images.
pub(crate) const PE_PDATA: u64 = 2;
/// DEX files: the base's references in the new file's numbering ([`crate::dex`]).
pub(crate) const DEX: u64 = 3;
/// DEX files inside compressed containers ([`crate::container`]): maps, then a container delta.
pub(crate) const CONTAINER_DEX: u64 = 4;
/// DEX and Java class files inside compressed containers: maps of several kinds, then a
/// container delta.
pub(crate) const CONTAINER_REMAPS: u64 = 5;
/// The relocation tables of ELF64 files.
pub(crate) const ELF_RELA: u64 = 6;
/// The exception table and base relocations of PE32+ images.
pub(crate) const PE_TABLES: u64 = 7;
/// Signed Mach-O images: the page hashes of their code signatures left to the decoder
/// ([`crate::codesign`]), around any other delta.
pub(crate) const MACHO_SIGNATURE: u64 = 8;
/// DEX files as [`DEX`], the references in annotations and encoded arrays rewritten too
/// ([`crate::dex::remap`]).
pub(crate) const DEX_VALUES: u64 = 9;
/// DEX files as [`DEX_VALUES`], the base's offsets into its data section moved by an offset map
/// too ([`crate::dex::remap`]).
pub(crate) const DEX_OFFSETS: u64 = 10;
/// Go's function table ([`go_funcs`]): alone, or added to the ARM64, ELF relocation or PE
/// table filter, which then follows it.
pub(crate) const GO_FUNCS: u64 = 16;

/// RELA entries both files need for the relocation filter.
const RELA_MIN_ENTRIES: usize = 64;

const PAGE_BITS: u32 = 12;

/// Bytes the filters' headers are read from: a slice, or the parts of the new data decoded so
/// far ([`Undo`]).
pub(crate) trait Bytes {
    /// The whole data's length.
    fn size(&self) -> usize;
    /// The `N` bytes at `at`, if inside the data.
    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]>;
}

impl Bytes for [u8] {
    fn size(&self) -> usize {
        self.len()
    }

    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        self.get(at..)?.first_chunk().copied()
    }
}

fn u16_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(data.read(i)?)))
}

fn u32_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.read(i)?))
}

fn u64_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(data.read(i)?)).ok()
}

/// Whether `data` starts like an executable: ELF, PE (with .NET assemblies) or thin Mach-O.
pub(crate) fn executable(data: &[u8]) -> bool {
    let pe = u32_at(data, 0x3c)
        .and_then(|at| data.get(at as usize..)?.get(..4))
        .is_some_and(|sig| sig == b"PE\0\0");
    data.starts_with(b"\x7fELF")
        || data.starts_with(b"MZ") && pe
        || data.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || data.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
}

/// The executable file ranges of an `AArch64` ELF or ARM64 Mach-O image, after its headers
/// (which the filter must leave as they are: the decoder reads them from its output).
pub(crate) fn code_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let (headers_end, segments) = if crate::approx::is_arm64(data) && data[0] == 0x7f {
        elf_segments(data)
    } else if crate::approx::is_arm64(data) {
        macho_segments(data)
    } else {
        None
    }
    .unwrap_or_default();
    for (start, len) in segments {
        let start = start.max(headers_end);
        let end = start.max(start.saturating_add(len)).min(data.len());
        if start < end {
            ranges.push((start, end));
        }
    }
    ranges
}

/// The end of the ELF and program headers, and the executable loadable segments.
#[allow(clippy::type_complexity)]
fn elf_segments(data: &[u8]) -> Option<(usize, Vec<(usize, usize)>)> {
    let phoff = u64_at(data, 0x20)?;
    let (entsize, count) = (u16_at(data, 0x36)?, u16_at(data, 0x38)?);
    let end = phoff.checked_add(entsize.checked_mul(count)?)?.max(64);
    let mut segments = Vec::new();
    for k in 0..count {
        let at = phoff + k * entsize;
        // PT_LOAD with PF_X.
        if u32_at(data, at)? == 1 && u32_at(data, at + 4)? & 1 != 0 {
            segments.push((u64_at(data, at + 8)?, u64_at(data, at + 32)?));
        }
    }
    Some((end, segments))
}

/// The end of the Mach-O header and load commands, and the executable segments.
#[allow(clippy::type_complexity)]
fn macho_segments(data: &[u8]) -> Option<(usize, Vec<(usize, usize)>)> {
    let count = usize::try_from(u32_at(data, 16)?).ok()?;
    let size = usize::try_from(u32_at(data, 20)?).ok()?;
    let end = size.checked_add(32)?;
    let mut segments = Vec::new();
    let mut at = 32;
    for _ in 0..count.min(4096) {
        let cmd = u32_at(data, at)?;
        let len = usize::try_from(u32_at(data, at + 4)?).ok()?;
        // LC_SEGMENT_64 with VM_PROT_EXECUTE in its initial protection.
        if cmd == 0x19 && u32_at(data, at + 60)? & 4 != 0 {
            segments.push((u64_at(data, at + 40)?, u64_at(data, at + 48)?));
        }
        if len < 8 {
            break;
        }
        at = at.checked_add(len)?;
    }
    Some((end, segments))
}

/// Rewrites the BL and ADRP fields in the code of `data` as absolute targets (`forward`) or
/// back as relative ones.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn arm64(data: &mut [u8], forward: bool) {
    for (start, end) in code_ranges(data) {
        let start = start.next_multiple_of(4);
        for pc in (start..end.saturating_sub(3)).step_by(4) {
            let Some(v) = u32_at(data, pc) else { break };
            let w = if v >> 26 == 0x25 {
                let here = (pc >> 2) as u32;
                let imm = if forward { v.wrapping_add(here) } else { v.wrapping_sub(here) };
                (v & 0xfc00_0000) | (imm & 0x03ff_ffff)
            } else if v & 0x9f00_0000 == 0x9000_0000 {
                let page = (pc >> PAGE_BITS) as u32;
                let imm = ((v >> 29) & 3) | (((v >> 5) & 0x7ffff) << 2);
                let imm = if forward { imm.wrapping_add(page) } else { imm.wrapping_sub(page) };
                (v & 0x9f00_001f) | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5)
            } else {
                continue;
            };
            data[pc..pc + 4].copy_from_slice(&w.to_le_bytes());
        }
    }
}

/// The file ranges of the code of an x86-64 ELF, PE or thin Mach-O image.
pub(crate) fn x86_code_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if data.len() >= 20 && data[..4] == *b"\x7fELF" && data[4] == 2 && u16_at(data, 18) == Some(62) {
        if let Some((headers_end, segments)) = elf_segments(data) {
            for (start, len) in segments {
                let start = start.max(headers_end);
                let end = start.max(start.saturating_add(len)).min(data.len());
                if start < end {
                    ranges.push((start, end));
                }
            }
        }
    } else if let Some(sections) = pe_code_sections(data).or_else(|| macho_x86_sections(data)) {
        ranges = sections;
    }
    ranges
}

/// The file ranges of the sections of a thin x86-64 Mach-O image that hold instructions. Its
/// executable segments would be wider: `__TEXT` also holds constants, strings, unwind tables
/// and (Go) line tables, where testing for fields costs decode time and saves nothing (38
/// tuning pairs at level 3: the same size, decode 1.5% slower).
fn macho_x86_sections(data: &[u8]) -> Option<Vec<(usize, usize)>> {
    if data.get(..8)? != [0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01] {
        return None;
    }
    let count = usize::try_from(u32_at(data, 16)?).ok()?;
    let mut ranges = Vec::new();
    let mut at = 32;
    for _ in 0..count.min(4096) {
        let cmd = u32_at(data, at)?;
        let len = usize::try_from(u32_at(data, at + 4)?).ok()?;
        if cmd == 0x19 {
            let sections = usize::try_from(u32_at(data, at + 64)?).ok()?;
            for k in 0..sections.min(len.saturating_sub(72) / 80) {
                let section = at + 72 + 80 * k;
                // S_ATTR_PURE_INSTRUCTIONS or S_ATTR_SOME_INSTRUCTIONS.
                if u32_at(data, section + 64)? & 0x8000_0400 != 0 {
                    let offset = usize::try_from(u32_at(data, section + 48)?).ok()?;
                    let end = offset.saturating_add(u64_at(data, section + 40)?).min(data.len());
                    if offset < end {
                        ranges.push((offset, end));
                    }
                }
            }
        }
        if len < 8 {
            break;
        }
        at = at.checked_add(len)?;
    }
    Some(ranges)
}

/// The file ranges of the executable sections of an x86-64 PE image.
fn pe_code_sections(data: &[u8]) -> Option<Vec<(usize, usize)>> {
    if data.get(..2)? != b"MZ" {
        return None;
    }
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok()?;
    if data.get(pe..pe + 4)? != b"PE\0\0" || u16_at(data, pe + 4)? != 0x8664 {
        return None;
    }
    let (sections, optional) = (u16_at(data, pe + 6)?, u16_at(data, pe + 20)?);
    let table = pe + 24 + optional;
    let mut ranges = Vec::new();
    for k in 0..sections {
        let at = table + 40 * k;
        // IMAGE_SCN_MEM_EXECUTE.
        if u32_at(data, at + 36)? & 0x2000_0000 != 0 {
            let raw_size = usize::try_from(u32_at(data, at + 16)?).ok()?;
            let raw = usize::try_from(u32_at(data, at + 20)?).ok()?;
            let end = raw.saturating_add(raw_size).min(data.len());
            if raw < end {
                ranges.push((raw, end));
            }
        }
    }
    Some(ranges)
}

/// Opcodes taking a `ModRM` byte whose RIP-relative form (`mod` 0, `rm` 5) has a 32-bit
/// displacement right after it: moves, loads, arithmetic, calls and jumps through memory.
const RIP_OPS: [u8; 18] = [
    0x01, 0x03, 0x09, 0x0b, 0x21, 0x23, 0x29, 0x2b, 0x31, 0x33, 0x39, 0x3b, 0x63, 0x85, 0x89,
    0x8b, 0x8d, 0xff,
];
/// The same after 0x0F: SSE moves and widening loads.
const RIP_OPS_0F: [u8; 10] = [0x10, 0x11, 0x28, 0x29, 0x6f, 0x7f, 0xb6, 0xb7, 0xbe, 0xbf];

/// Per byte: 1 if in [`RIP_OPS`], 2 if in [`RIP_OPS_0F`] (the decoders test every byte near
/// a field lead, and searching the lists was most of that).
const RIP_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut k = 0;
    while k < RIP_OPS.len() {
        table[RIP_OPS[k] as usize] |= 1;
        k += 1;
    }
    let mut k = 0;
    while k < RIP_OPS_0F.len() {
        table[RIP_OPS_0F[k] as usize] |= 2;
        k += 1;
    }
    table
};

/// Whether a 32-bit relative reference starts at `f` in x86-64 code: the field of a
/// `call`/`jmp` (E8/E9), a conditional jump (0F 80–8F) or a RIP-relative operand, told by the
/// opcode bytes before it alone (as Zucchini's rel32 finders scan, without decoding) and
/// kept when its target lies in `data`.
#[inline(always)]
pub(crate) fn x86_field_at(data: &[u8], f: usize) -> bool {
    let Some(word) = data.get(f..f + 4) else {
        return false;
    };
    let opcode = |k: usize| f.checked_sub(k).and_then(|i| data.get(i).copied());
    let starts = matches!(opcode(1), Some(0xe8 | 0xe9))
        || (opcode(2) == Some(0x0f) && opcode(1).is_some_and(|b| (0x80..=0x8f).contains(&b)))
        || (opcode(1).is_some_and(|m| m & 0xc7 == 5)
            && (opcode(2).is_some_and(|b| RIP_TABLE[usize::from(b)] & 1 != 0)
                || (opcode(3) == Some(0x0f)
                    && opcode(2).is_some_and(|b| RIP_TABLE[usize::from(b)] & 2 != 0))));
    if !starts {
        return false;
    }
    let rel = i64::from(i32::from_le_bytes([word[0], word[1], word[2], word[3]]));
    #[allow(clippy::cast_possible_wrap)]
    let target = (f + 4) as i64 + rel;
    #[allow(clippy::cast_possible_wrap)]
    let inside = (0..data.len() as i64).contains(&target);
    inside
}

/// [`x86_field_at`] for `f` from the bytes `data[f - 3..f + 4]` (`window`), without branches:
/// the decoders test every byte of code this way, and a branch on the lead byte is
/// mispredicted at about one byte in five.
#[inline(always)]
#[allow(clippy::needless_bitwise_bool)]
pub(crate) fn x86_field_in(window: &[u8; 7], f: usize, len: usize) -> bool {
    let [o3, o2, o1, w0, w1, w2, w3] = *window;
    let rip = RIP_TABLE[usize::from(o2)];
    let starts = (o1 & 0xfe == 0xe8)
        | ((o2 == 0x0f) & (o1 & 0xf0 == 0x80))
        | ((o1 & 0xc7 == 5) & ((rip & 1 != 0) | ((o3 == 0x0f) & (rip & 2 != 0))));
    #[allow(clippy::cast_possible_wrap)]
    let target = (f + 4) as i64 + i64::from(i32::from_le_bytes([w0, w1, w2, w3]));
    #[allow(clippy::cast_possible_wrap)]
    let inside = (0..len as i64).contains(&target);
    starts & inside
}

/// The file range of the exception table (`.pdata`: `RUNTIME_FUNCTION` entries of 12 bytes)
/// of an x86-64 PE image, whole entries only.
fn pdata_range(data: &(impl Bytes + ?Sized)) -> Option<(usize, usize)> {
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok()?;
    if u16_at(data, pe + 4)? != 0x8664 {
        return None;
    }
    let (start, end) = pe_directory(data, 3)?;
    Some((start, end - (end - start) % 12))
}

/// The file range of data directory `k` of a PE32+ image, after the headers that locate it.
fn pe_directory(data: &(impl Bytes + ?Sized), k: usize) -> Option<(usize, usize)> {
    if data.read(0)? != *b"MZ" {
        return None;
    }
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok()?;
    if data.read(pe)? != *b"PE\0\0" {
        return None;
    }
    let (sections, optional) = (u16_at(data, pe + 6)?, u16_at(data, pe + 20)?);
    let header = pe + 24;
    if u16_at(data, header)? != 0x20b || usize::try_from(u32_at(data, header + 108)?).ok()? <= k {
        return None;
    }
    let rva = usize::try_from(u32_at(data, header + 112 + 8 * k)?).ok()?;
    let size = usize::try_from(u32_at(data, header + 116 + 8 * k)?).ok()?;
    let table = header + optional;
    (0..sections).find_map(|k| {
        let at = table + 40 * k;
        let virtual_size = usize::try_from(u32_at(data, at + 8)?).ok()?;
        let address = usize::try_from(u32_at(data, at + 12)?).ok()?;
        let raw_size = usize::try_from(u32_at(data, at + 16)?).ok()?;
        let raw = usize::try_from(u32_at(data, at + 20)?).ok()?;
        if rva < address || rva - address >= virtual_size.max(raw_size) {
            return None;
        }
        let start = raw.checked_add(rva - address)?;
        let end = start
            .checked_add(size)?
            .min(raw.checked_add(raw_size)?)
            .min(data.size());
        // The headers that locate the table must stay as they are.
        let start = start.max(table + 40 * sections);
        (start < end).then_some((start, end))
    })
}

/// The virtual address range a PE32+ image is linked at: its preferred base and size.
pub(crate) fn pe_image(data: &[u8]) -> Option<(u64, u64)> {
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok()?;
    if data.get(..2)? != b"MZ" || data.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let header = pe + 24;
    if u16_at(data, header)? != 0x20b {
        return None;
    }
    let base = u64::from_le_bytes(*data.get(header + 24..)?.first_chunk()?);
    let size = u64::from(u32_at(data, header + 56)?);
    Some((base, base.checked_add(size)?))
}

/// Rewrites the base relocations of a PE32+ image: each block's page as the step from the
/// previous block's, each entry's offset in the page as the step from the previous entry's
/// in the block (`forward`), or back; the block sizes and entry types stay. Runs of pointers
/// that moved then read the same (gh −4.4%, Electron −2.4% at level 3).
pub(crate) fn relocations(data: &mut [u8], forward: bool) {
    if let Some((start, end)) = pe_directory(data, 5) {
        relocation_blocks(&mut data[start..end], forward);
    }
}

/// [`relocations`] on the base relocation directory `data`: blocks read past its end stop the
/// walk as they would in the whole image (their end would lie past the directory's).
fn relocation_blocks(data: &mut [u8], forward: bool) {
    let (mut at, mut last_page, end) = (0, 0u32, data.len());
    while let (Some(page), Some(size)) = (u32_at(data, at), u32_at(data, at + 4)) {
        let Some(block_end) = usize::try_from(size).ok().and_then(|s| at.checked_add(s)) else {
            break;
        };
        if size < 8 || block_end > end {
            break;
        }
        let plain = if forward { page } else { page.wrapping_add(last_page) };
        let coded = if forward { page.wrapping_sub(last_page) } else { plain };
        data[at..at + 4].copy_from_slice(&coded.to_le_bytes());
        last_page = plain;
        let mut last = 0u16;
        for e in (at + 8..block_end - 1).step_by(2) {
            let entry = u16::from_le_bytes([data[e], data[e + 1]]);
            let offset = if forward { entry & 0xfff } else { entry.wrapping_add(last) & 0xfff };
            let low = if forward { offset.wrapping_sub(last) & 0xfff } else { offset };
            data[e..e + 2].copy_from_slice(&((entry & 0xf000) | low).to_le_bytes());
            last = offset;
        }
        at = block_end;
    }
}

/// The exception table and base relocations of a PE32+ image ([`pdata`], [`relocations`]).
fn pe_tables(data: &mut [u8], forward: bool) {
    if forward {
        pdata(data, true);
        relocations(data, true);
    } else {
        relocations(data, false);
        pdata(data, false);
    }
}

/// Rewrites the exception table of an x86-64 PE image: each entry's start as the gap after
/// the previous entry's end, its end as its length, its unwind data as the step from the
/// previous one's (`forward`), or back. Functions that only moved then read the same.
pub(crate) fn pdata(data: &mut [u8], forward: bool) {
    if let Some((start, end)) = pdata_range(data) {
        pdata_entries(&mut data[start..end], forward);
    }
}

/// [`pdata`] on the exception table `data` (whole entries).
fn pdata_entries(data: &mut [u8], forward: bool) {
    let (mut last_end, mut last_unwind) = (0u32, 0u32);
    for at in (0..data.len()).step_by(12) {
        let field = |k: usize| u32_at(data, at + 4 * k).unwrap_or(0);
        let (a, b, c) = (field(0), field(1), field(2));
        let (begin, finish, unwind) = if forward {
            (a, b, c)
        } else {
            let begin = a.wrapping_add(last_end);
            (begin, b.wrapping_add(begin), c.wrapping_add(last_unwind))
        };
        let coded = [
            begin.wrapping_sub(last_end),
            finish.wrapping_sub(begin),
            unwind.wrapping_sub(last_unwind),
        ];
        let plain = [begin, finish, unwind];
        let words = if forward { coded } else { plain };
        for (k, w) in words.iter().enumerate() {
            data[at + 4 * k..at + 4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
        (last_end, last_unwind) = (finish, unwind);
    }
}

/// The file ranges of the RELA tables (section type 4, 24-byte entries) of a little-endian
/// ELF64 file, whole entries, apart from each other and from the ELF and section headers
/// (which the filter must leave as they are: the decoder reads them from its output).
fn rela_ranges(data: &(impl Bytes + ?Sized)) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if data.read(0) != Some(*b"\x7fELF\x02\x01") {
        return ranges;
    }
    let (Some(shoff), Some(entsize), Some(count)) =
        (u64_at(data, 0x28), u16_at(data, 0x3a), u16_at(data, 0x3c))
    else {
        return ranges;
    };
    let Some(table_end) = shoff.checked_add(entsize * count).filter(|&e| e <= data.size()) else {
        return ranges;
    };
    if entsize < 0x40 || shoff < 0x40 {
        return ranges;
    }
    for k in 0..count {
        let header = shoff + k * entsize;
        let (Some(kind), Some(offset), Some(size), Some(entry)) = (
            u32_at(data, header + 4),
            u64_at(data, header + 0x18),
            u64_at(data, header + 0x20),
            u64_at(data, header + 0x38),
        ) else {
            continue;
        };
        let Some(end) = offset.checked_add(size / 24 * 24) else {
            continue;
        };
        if kind == 4 && entry == 24 && offset >= 0x40 && end > offset && end <= data.size()
            && (end <= shoff || offset >= table_end)
        {
            ranges.push((offset, end));
        }
    }
    ranges.sort_unstable();
    let mut last = 0;
    ranges.retain(|&(start, end)| {
        let apart = start >= last;
        if apart {
            last = end;
        }
        apart
    });
    ranges
}

/// Rewrites the RELA tables of an ELF64 file: each entry's offset and addend as the step from
/// the previous entry's (`forward`), or back. Tables of pointers that only moved then read
/// the same (Chrome 155 at level 3: −15%).
pub(crate) fn rela(data: &mut [u8], forward: bool) {
    for (start, end) in rela_ranges(data) {
        rela_entries(&mut data[start..end], forward);
    }
}

/// [`rela`] on one RELA table `data` (whole entries).
fn rela_entries(data: &mut [u8], forward: bool) {
    let (mut last_offset, mut last_addend) = (0u64, 0u64);
    for at in (0..data.len()).step_by(24) {
        let word = |data: &[u8], k: usize| {
            u64::from_le_bytes(*data[at + k..].first_chunk().unwrap_or(&[0; 8]))
        };
        let (a, c) = (word(data, 0), word(data, 16));
        let (offset, addend) = if forward {
            (a, c)
        } else {
            (a.wrapping_add(last_offset), c.wrapping_add(last_addend))
        };
        let (a, c) = if forward {
            (offset.wrapping_sub(last_offset), addend.wrapping_sub(last_addend))
        } else {
            (offset, addend)
        };
        data[at..at + 8].copy_from_slice(&a.to_le_bytes());
        data[at + 16..at + 24].copy_from_slice(&c.to_le_bytes());
        (last_offset, last_addend) = (offset, addend);
    }
}

/// Whether `data` is an ELF64 file with enough relocation entries for the RELA filter.
fn has_rela(data: &[u8]) -> bool {
    rela_ranges(data).iter().map(|r| (r.1 - r.0) / 24).sum::<usize>() >= RELA_MIN_ENTRIES
}

/// Where Go's function table starts and its number of functions, after a Go 1.20+ header at
/// `at` (magic F1 FF FF FF, two zero bytes, an instruction size of 1, 2 or 4 and 8-byte
/// pointers) whose table offsets rise from its end and whose function table fits in `data`.
/// Read from the header alone, which [`go_funcs`] leaves as it is.
fn go_functab(data: &(impl Bytes + ?Sized), at: usize) -> Option<(usize, usize)> {
    let header: [u8; 72] = data.read(at)?;
    let field = |k: usize| u64_at(&header[..], 8 + 8 * k).unwrap_or(usize::MAX);
    // Function count; name, compile unit, file, pc and function table offsets.
    let (count, offsets) = (field(0), [3, 4, 5, 6, 7].map(field));
    let end = count.checked_add(1)?.checked_mul(8)?.checked_add(offsets[4])?;
    (header[..6] == [0xf1, 0xff, 0xff, 0xff, 0, 0]
        && matches!(header[6], 1 | 2 | 4)
        && header[7] == 8
        && count > 0
        && offsets[0] >= 72
        && offsets.is_sorted()
        && end <= data.size() - at)
        .then_some((at + offsets[4], count))
}

/// The first 8-aligned [`go_functab`] header in `data`.
fn go_header(data: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let at = from + ndelta_memmem::find(data.get(from..)?, &[0xf1, 0xff, 0xff, 0xff, 0, 0])?;
        if at % 8 == 0 && go_functab(data, at).is_some() {
            return Some(at);
        }
        from = at + 1;
    }
}

/// The fields of a Go function record that [`go_funcs`] codes as steps: the code, name and
/// pc-table (pcsp, pcfile, pcln) offsets and the first line, as u32 indices.
const GO_STEPPED: [usize; 6] = [0, 1, 4, 5, 6, 9];

/// Rewrites Go's function table (Go 1.20 on): each entry's code and record offsets, and in
/// each function's record the [`GO_STEPPED`] fields, as the steps from the previous entry's
/// or record's (`forward`), or back. Each kind of offset moves by its own amount after a
/// change, so nearly every record differed; the steps of functions that did not change
/// read the same. A record is rewritten only after the table and the record rewritten
/// before, so any data comes back exactly. One pass, entry by entry, each record through its
/// entry's plain offset (an entry before it is coded, after it is restored): the table and the
/// records were walked twice, which at level 1 was most of what the filter cost (k9s, 162,000
/// functions over 14 MB).
pub(crate) fn go_funcs(data: &mut [u8], header: usize, forward: bool) {
    let Some((table, count)) = go_functab(data, header) else {
        return;
    };
    let (head, records) = data.split_at_mut(table + 8 * (count + 1));
    let mut last = [0u32; GO_STEPPED.len()];
    go_entries(&mut head[table..], count, records.len(), forward, |at| {
        go_record(&mut records[at..at + 40], &mut last, forward);
    });
}

/// Rewrites the entries of Go's function table `entries` ([`go_funcs`]), calling `record` with
/// each function record's offset in the `records` bytes after the table, in order: records
/// start after the one before and end inside.
#[inline(always)]
fn go_entries(entries: &mut [u8], count: usize, records: usize, forward: bool, mut record: impl FnMut(usize)) {
    let start = entries.len();
    let mut last_entry = [0u32; 2];
    // Where the next record may start, from the end of the table.
    let mut free = 0;
    for (k, entry) in entries.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let [code, record_at] = entry.as_chunks_mut::<4>().0 else { break };
        step_u32(code, &mut last_entry[0], forward);
        let at = step_u32(record_at, &mut last_entry[1], forward) as usize;
        let Some(at) = at.checked_sub(start).filter(|&at| at >= free && k < count && at + 40 <= records) else {
            continue;
        };
        free = at + 40;
        record(at);
    }
}

/// Rewrites the [`GO_STEPPED`] fields of the 40-byte function record `record`, from `last`.
#[inline(always)]
fn go_record(record: &mut [u8], last: &mut [u32; GO_STEPPED.len()], forward: bool) {
    let fields = record.as_chunks_mut::<4>().0;
    for (last, f) in last.iter_mut().zip(GO_STEPPED) {
        step_u32(&mut fields[f], last, forward);
    }
}

/// Codes `word` as its step from `last` (`forward`), or back; `last` becomes its plain value,
/// which is returned.
#[inline(always)]
fn step_u32(word: &mut [u8; 4], last: &mut u32, forward: bool) -> u32 {
    let v = u32::from_le_bytes(*word);
    let plain = if forward { v } else { v.wrapping_add(*last) };
    *word = (if forward { v.wrapping_sub(*last) } else { plain }).to_le_bytes();
    *last = plain;
    plain
}

/// Bytes read through [`Reads`]: the ranges, for checking that nothing undone before they
/// would be read changes them.
#[cfg(feature = "std")]
struct Reads<'a, B: ?Sized> {
    data: &'a B,
    ranges: core::cell::RefCell<Vec<(usize, usize)>>,
}

#[cfg(feature = "std")]
impl<B: Bytes + ?Sized> Bytes for Reads<'_, B> {
    fn size(&self) -> usize {
        self.data.size()
    }

    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        self.ranges.borrow_mut().push((at, at.saturating_add(N)));
        self.data.read(at)
    }
}

/// A table [`Undo`] restores as one pass over its file range.
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug)]
enum Table {
    Rela,
    Pdata,
    Relocations,
}

/// A filter undone on the new data while it is decoded, front to back: each table the filter
/// rewrote is restored once all of it is decoded, Go's function records once the tables before
/// them are, and the data before the next one still to restore is final. The result is the
/// whole data's [`Choice::apply`] undoing: the tables lie apart and apart from the headers that
/// locate them, and Go's table is restored after every table before it, as there after all.
#[cfg(feature = "std")]
#[derive(Debug)]
pub(crate) struct Undo {
    /// The table filter's tables in file order, and how many are restored.
    tables: Vec<(usize, usize, Table)>,
    restored: usize,
    /// Go's function table: where it starts and its function count; where its records start
    /// once it is restored, and how many of them are.
    go: Option<(usize, usize)>,
    records: Option<Vec<usize>>,
    records_done: usize,
    /// The last record's plain fields.
    last: [u32; GO_STEPPED.len()],
    /// What the last [`Undo::advance`] rewrote, about.
    pub(crate) changed: core::ops::Range<usize>,
}

#[cfg(feature = "std")]
impl Undo {
    /// How `choice` is undone on the new data `data` (read from its headers), or `None` if it
    /// is only undone on the whole data: a filter other than the ELF relocation one, the PE
    /// tables one and Go's function table, or tables that overlap.
    pub(crate) fn plan(choice: Choice, data: &(impl Bytes + ?Sized)) -> Option<Self> {
        let mut tables = Vec::new();
        match choice.filter & !GO_FUNCS {
            0 => {}
            ELF_RELA => tables.extend(rela_ranges(data).into_iter().map(|(s, e)| (s, e, Table::Rela))),
            PE_TABLES => {
                // The whole data's undoing reads the exception table's headers after restoring
                // the base relocations: both are read here, if those are none of these headers.
                let reads = Reads { data, ranges: core::cell::RefCell::new(Vec::new()) };
                let pdata = pdata_range(&reads);
                if let Some((s, e)) = pe_directory(data, 5) {
                    if reads.ranges.borrow().iter().any(|r| r.0 < e && s < r.1) {
                        return None;
                    }
                    tables.push((s, e, Table::Relocations));
                }
                tables.extend(pdata.map(|(s, e)| (s, e, Table::Pdata)));
                tables.sort_unstable_by_key(|t| t.0);
            }
            _ => return None,
        }
        if tables.windows(2).any(|w| w[0].1 > w[1].0) {
            return None;
        }
        let go = if choice.filter & GO_FUNCS == 0 {
            None
        } else {
            let at = choice.go[1];
            if tables.iter().any(|t| t.0 < at.saturating_add(72) && at < t.1) {
                return None;
            }
            go_functab(data, at)
        };
        Some(Self { tables, restored: 0, go, records: None, records_done: 0, last: [0; GO_STEPPED.len()], changed: 0..0 })
    }

    /// Restores what can be of `held`, the new data from `held_at` on as far as decoded (all
    /// of the data's `size` bytes when it ends there), and returns where the data still to
    /// restore starts (`usize::MAX`: none).
    pub(crate) fn advance(&mut self, held: &mut [u8], held_at: usize, size: usize) -> usize {
        let decoded = held_at + held.len();
        let (mut from, mut to) = (usize::MAX, 0);
        let mut change = |s: usize, e: usize| (from, to) = (from.min(s), to.max(e));
        while let Some(&(s, e, table)) = self.tables.get(self.restored) {
            if e > decoded {
                break;
            }
            change(s, e);
            let range = &mut held[s - held_at..e - held_at];
            match table {
                Table::Rela => rela_entries(range, false),
                Table::Pdata => pdata_entries(range, false),
                Table::Relocations => relocation_blocks(range, false),
            }
            self.restored += 1;
        }
        // Go's table and records follow every table that starts before their end.
        let pending = self.tables.get(self.restored).map_or(usize::MAX, |t| t.0);
        let mut next = pending;
        if let Some((table, count)) = self.go {
            let end = table + 8 * (count + 1);
            if self.records.is_none() {
                if end <= decoded && end <= pending {
                    change(table, end);
                    let mut records = Vec::new();
                    go_entries(&mut held[table - held_at..end - held_at], count, size - end, false, |at| {
                        records.push(end + at);
                    });
                    self.records = Some(records);
                } else {
                    next = next.min(table);
                }
            }
            if let Some(records) = &self.records {
                while let Some(&at) = records.get(self.records_done) {
                    if at + 40 > decoded || at + 40 > pending {
                        next = next.min(at);
                        break;
                    }
                    change(at, at + 40);
                    go_record(&mut held[at - held_at..at - held_at + 40], &mut self.last, false);
                    self.records_done += 1;
                }
            }
        }
        self.changed = from..to;
        next
    }
}

/// A filter, and where Go's function table header is in the base and in the new data (for
/// [`GO_FUNCS`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Choice {
    pub(crate) filter: u64,
    pub(crate) go: [usize; 2],
}

impl Choice {
    /// `data` (the base: `side` 0, the new data: 1) with the filter applied (`forward`) or undone.
    pub(crate) fn apply(self, data: &mut [u8], side: usize, forward: bool) {
        apply(self.filter, self.go[side], data, forward);
    }

    /// `data` (`side` as for [`Choice::apply`]) with the filter applied.
    pub(crate) fn filtered(self, data: &[u8], side: usize) -> Vec<u8> {
        let mut out = data.to_vec();
        self.apply(&mut out, side, true);
        out
    }
}

/// The filter that may help `base` and `new` at `level`, if any: the DEX one for DEX files
/// (if `jvm`), else a table filter, with Go's function table if both are Go binaries, up to
/// the default level (above it the approximate copies predict moved offsets better: 3 of 15
/// Go pairs larger at level 5, up to 4.8%, against the table filter alone).
pub(crate) fn choice(base: &[u8], new: &[u8], level: u8, jvm: bool) -> Option<Choice> {
    if jvm && crate::dex::is_dex(base) && crate::dex::is_dex(new) {
        return Some(Choice { filter: DEX, go: [0; 2] });
    }
    let tables = table_choice(base, new, level);
    let go = (level <= crate::DEFAULT_LEVEL
        && crate::tune::get("GOFUNCS", 1) == 1
        && executable(base)
        && executable(new))
        .then(|| Some([go_header(base)?, go_header(new)?]))
        .flatten();
    match go {
        Some(go) => Some(Choice { filter: tables.unwrap_or(0) | GO_FUNCS, go }),
        None => tables.map(|filter| Choice { filter, go: [0; 2] }),
    }
}

/// The table filter of [`choice`]: the PE one for x86-64 Windows images (at every level: they
/// never lost), the ELF relocation one, the ARM64 one above the default level.
fn table_choice(base: &[u8], new: &[u8], level: u8) -> Option<u64> {
    if [base, new]
        .iter()
        .all(|&d| pdata_range(d).is_some() || pe_directory(d, 5).is_some())
    {
        Some(PE_TABLES)
    } else if crate::tune::get("RELA", 1) == 1 && has_rela(base) && has_rela(new) {
        Some(ELF_RELA)
    } else if level > crate::DEFAULT_LEVEL
        && crate::approx::is_arm64(base)
        && crate::approx::is_arm64(new)
    {
        Some(ARM64)
    } else {
        None
    }
}

/// Whether filter `filter` rewrites data that it can restore exactly (forward, then back).
pub(crate) const fn in_place(filter: u64) -> bool {
    matches!(filter & !GO_FUNCS, ARM64 | PE_PDATA | ELF_RELA | PE_TABLES) || filter == GO_FUNCS
}

/// Whether filter `filter` never lost to the plain delta, so that none is coded to compare.
pub(crate) const fn never_lost(filter: u64) -> bool {
    matches!(filter & !GO_FUNCS, ELF_RELA | PE_TABLES) || filter == GO_FUNCS
}

/// `data` with filter `filter` applied (`forward`) or undone; Go's function table from the
/// header at `go`.
fn apply(filter: u64, go: usize, data: &mut [u8], forward: bool) {
    let with_go = filter & GO_FUNCS != 0;
    if with_go && forward {
        go_funcs(data, go, true);
    }
    match filter & !GO_FUNCS {
        ARM64 => arm64(data, forward),
        PE_PDATA => pdata(data, forward),
        ELF_RELA => rela(data, forward),
        PE_TABLES => pe_tables(data, forward),
        _ => {}
    }
    if with_go && !forward {
        go_funcs(data, go, false);
    }
}

/// The filter of a filtered delta (with Go's function table: the header offsets in the base
/// and the new data after it) and the inner delta after them.
pub(crate) fn split(delta: &[u8]) -> Result<(Choice, &[u8]), Error> {
    let (filter, mut used) = crate::read_varint(delta)?;
    let with_go = filter & GO_FUNCS != 0 && matches!(filter & !GO_FUNCS, 0 | ARM64 | ELF_RELA | PE_TABLES);
    if !(ARM64..=DEX_OFFSETS).contains(&filter) && !with_go {
        return Err(Error::Corrupt);
    }
    let mut go = [0; 2];
    if with_go {
        for at in &mut go {
            let (v, n) = crate::read_varint(&delta[used..])?;
            *at = usize::try_from(v).map_err(|_| Error::Corrupt)?;
            used += n;
        }
    }
    Ok((Choice { filter, go }, &delta[used..]))
}

/// Writes `choice`'s filter and Go header offsets as [`split`] reads them.
pub(crate) fn write(choice: Choice, out: &mut Vec<u8>) {
    crate::write_varint(out, choice.filter);
    if choice.filter & GO_FUNCS != 0 {
        for at in choice.go {
            crate::write_varint(out, at as u64);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n.max(1) as u64) as usize
        }

        /// Up to `max` random bytes.
        fn filler(&mut self, max: usize) -> Vec<u8> {
            let len = self.below(max);
            (0..len).map(|_| self.below(256) as u8).collect()
        }
    }

    fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
        data[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// Go's function table of `n` functions at the 8-aligned end of `out`, returning where its
    /// header is.
    fn go_table(out: &mut Vec<u8>, n: usize, rng: &mut Rng) -> usize {
        out.resize(out.len().next_multiple_of(8), 0);
        let at = out.len();
        out.extend_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        for v in [n, 1, 0x40_1000, 72, 72, 72, 72, 72] {
            out.extend_from_slice(&(v as u64).to_le_bytes());
        }
        let table = out.len();
        let start = 8 * (n + 1);
        out.resize(table + start + 40 * n + 64, 0);
        let mut code = 0;
        for k in 0..n {
            code += 16 + rng.below(400) as u32;
            put(out, table + 8 * k, &code.to_le_bytes());
            put(out, table + 8 * k + 4, &((start + 40 * k) as u32).to_le_bytes());
            let fields: Vec<u8> = (0..10).flat_map(|f| ((k * 40 + f * 7 + rng.below(3)) as u32).to_le_bytes()).collect();
            put(out, table + start + 40 * k, &fields);
        }
        at
    }

    /// An ELF64 image: two RELA tables among filler, Go's function table between them if
    /// `go`, the section headers last; with the filter's choice.
    fn elf(rng: &mut Rng, go: bool) -> (Vec<u8>, Choice) {
        let mut out = vec![0u8; 0x40];
        put(&mut out, 0, b"\x7fELF\x02\x01");
        out.extend(rng.filler(3000));
        let mut ranges = Vec::new();
        let mut header = 0;
        for k in 0..2 {
            let start = out.len();
            let mut offset = 0x1000u64;
            for _ in 0..64 + rng.below(300) {
                offset += 8 * rng.below(4) as u64;
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&8u64.to_le_bytes());
                out.extend_from_slice(&(offset * 3).to_le_bytes());
            }
            ranges.push((start, out.len()));
            out.extend(rng.filler(5000));
            if k == 0 && go {
                header = go_table(&mut out, 50 + rng.below(200), rng);
                out.extend(rng.filler(5000));
            }
        }
        let shoff = out.len();
        put(&mut out, 0x28, &(shoff as u64).to_le_bytes());
        put(&mut out, 0x3a, &0x40u16.to_le_bytes());
        put(&mut out, 0x3c, &3u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 0x40]);
        for (start, end) in ranges {
            let mut section = [0u8; 0x40];
            put(&mut section, 4, &4u32.to_le_bytes());
            put(&mut section, 0x18, &(start as u64).to_le_bytes());
            put(&mut section, 0x20, &((end - start) as u64).to_le_bytes());
            put(&mut section, 0x38, &24u64.to_le_bytes());
            out.extend_from_slice(&section);
        }
        let filter = if go { ELF_RELA | GO_FUNCS } else { ELF_RELA };
        (out, Choice { filter, go: [0, header] })
    }

    /// A PE32+ image, one section from 0x400 on its file offsets: Go's function table if `go`,
    /// the exception table, then the base relocations.
    fn pe(rng: &mut Rng, go: bool) -> (Vec<u8>, Choice) {
        let mut out = vec![0u8; 0x400];
        put(&mut out, 0, b"MZ");
        out[0x3c] = 0x40;
        put(&mut out, 0x40, b"PE\0\0");
        put(&mut out, 0x44, &0x8664u16.to_le_bytes());
        out[0x46] = 1;
        out[0x54] = 0xf0;
        let header = 0x58;
        put(&mut out, header, &0x20bu16.to_le_bytes());
        out[header + 108] = 16;
        out.extend(rng.filler(4000));
        let go_at = if go { go_table(&mut out, 50 + rng.below(200), rng) } else { 0 };
        out.extend(rng.filler(4000));
        let pdata = out.len();
        let mut begin = 0x1000u32;
        for _ in 0..rng.below(500) {
            let end = begin + 1 + rng.below(300) as u32;
            for v in [begin, end, 0x9000 + begin / 4] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            begin = end + rng.below(16) as u32;
        }
        let pdata_end = out.len();
        out.extend(rng.filler(4000));
        let relocs = out.len();
        for page in 0..rng.below(40) as u32 {
            let n = 1 + rng.below(30);
            out.extend_from_slice(&(0x1000 * (page + 1)).to_le_bytes());
            out.extend_from_slice(&(8 + 2 * n as u32).to_le_bytes());
            for _ in 0..n {
                out.extend_from_slice(&(0xa000 | rng.below(0x1000) as u16).to_le_bytes());
            }
        }
        let relocs_end = out.len();
        out.extend(rng.filler(4000));
        for (k, (start, end)) in [(3, (pdata, pdata_end)), (5, (relocs, relocs_end))] {
            put(&mut out, header + 112 + 8 * k, &(start as u32).to_le_bytes());
            put(&mut out, header + 116 + 8 * k, &((end - start) as u32).to_le_bytes());
        }
        let size = (out.len() - 0x400) as u32;
        let section = header + 0xf0;
        for (k, v) in [size, 0x400, size, 0x400].iter().enumerate() {
            put(&mut out, section + 8 + 4 * k, &v.to_le_bytes());
        }
        let filter = if go { PE_TABLES | GO_FUNCS } else { PE_TABLES };
        (out, Choice { filter, go: [0, go_at] })
    }

    /// `data` with `choice` undone as [`Undo`] undoes it while it is decoded, in pieces of
    /// random sizes, or whole where it cannot.
    fn streamed(choice: Choice, data: &[u8], rng: &mut Rng) -> Vec<u8> {
        let Some(mut undo) = Undo::plan(choice, data) else {
            let mut whole = data.to_vec();
            choice.apply(&mut whole, 1, false);
            return whole;
        };
        let (mut out, mut held, mut held_at, mut at) = (Vec::new(), Vec::new(), 0, 0);
        while at < data.len() {
            let n = (1 + rng.below(6000)).min(data.len() - at);
            held.extend_from_slice(&data[at..at + n]);
            at += n;
            let done = undo.advance(&mut held, held_at, data.len()).min(held_at + held.len()) - held_at;
            out.extend_from_slice(&held[..done]);
            held.drain(..done);
            held_at += done;
        }
        assert_eq!(held.len(), 0);
        out
    }

    /// Undone while decoded, filtered images come back as undone whole: as made, and with
    /// bytes of their headers and tables damaged (any delta must decode one way).
    #[test]
    fn undo_in_order_matches_the_whole_undoing() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut planned = 0;
        for case in 0..400 {
            let (plain, choice) = if case % 2 == 0 { elf(&mut rng, case % 4 == 0) } else { pe(&mut rng, case % 4 == 1) };
            let mut data = plain.clone();
            choice.apply(&mut data, 1, true);
            if case % 3 != 0 {
                for _ in 0..=rng.below(4) {
                    let at = if rng.below(2) == 0 { rng.below(0x200) } else { rng.below(data.len()) };
                    data[at] = rng.below(256) as u8;
                }
            }
            planned += usize::from(Undo::plan(choice, &data[..]).is_some());
            let mut whole = data.clone();
            choice.apply(&mut whole, 1, false);
            if case % 3 == 0 {
                assert_eq!(whole, plain, "case {case}");
            }
            assert_eq!(streamed(choice, &data, &mut rng), whole, "case {case}");
        }
        assert!(planned > 300, "{planned}");
    }
}
