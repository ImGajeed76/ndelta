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

use crate::grow::{Full, Grow, collected, with_room};
use crate::prelude::*;

use crate::Error;

/// First byte of a filtered delta; the filter, then an ordinary delta follow.
pub(crate) const FILTER_BYTE: u8 = 0x20;
/// The ARM64 filter.
pub(crate) const ARM64: u64 = 1;
/// Retired filters, refused by decoders and never written again (FORMAT.md, filter layer): 2
/// (the PE exception table alone; filter 7 took it), 3 and 9 (DEX without the offset map,
/// superseded by 10) and 4 (DEX in containers, superseded by 5). No encoder wrote them after.
const RETIRED: [u64; 4] = [2, 3, 4, 9];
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
/// DEX files: the base's references in the new file's numbering, those in annotations and
/// encoded arrays too, and its offsets into its data section moved by an offset map
/// ([`crate::dex::remap`]).
pub(crate) const DEX_OFFSETS: u64 = 10;
/// The relocation tables of ELF64 files as [`ELF_RELA`], and their unwind tables ([`unwind`]).
pub(crate) const ELF_TABLES: u64 = 11;
/// The unwind tables of Mach-O images ([`macho_tables`]).
pub(crate) const MACHO_TABLES: u64 = 12;
/// The PE tables of [`PE_TABLES`] and the unwind data of x86-64 PE images ([`pe_unwind`]).
pub(crate) const PE_UNWIND: u64 = 13;
/// Go's function table ([`go_funcs`]): alone, or added to the ARM64, ELF or PE table filter,
/// which then follows it.
pub(crate) const GO_FUNCS: u64 = 16;
/// On [`ELF_RELA`] and [`ELF_TABLES`]: the base's RELATIVE relocations hold their addends in
/// their words, which [`addends`] codes as the difference from it; twice this, the new data's.
pub(crate) const ADDENDS: u64 = 32;
/// On [`ELF_RELA`] and [`ELF_TABLES`] of ARM64 images: the [`ARM64`] filter's rewriting of the
/// code too, after the table filter's (undone before it).
pub(crate) const ARM64_CODE: u64 = 128;
/// The bits added to a table filter: Go's function table, the addends of each side and the ARM64
/// code.
const FLAGS: u64 = GO_FUNCS | ADDENDS | ADDENDS << 1 | ARM64_CODE;

/// The table filter of `filter`, without the bits added to it.
pub(crate) const fn table_filter(filter: u64) -> u64 {
    filter & !FLAGS
}

/// RELA entries both files need for the relocation filter.
const RELA_MIN_ENTRIES: usize = 64;
/// Entries of `.eh_frame_hdr`'s table both files need for the unwind tables' filter.
const UNWIND_MIN_ENTRIES: usize = 64;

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

pub(crate) fn u16_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(data.read(i)?)))
}

pub(crate) fn u32_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.read(i)?))
}

/// A 64-bit field as a position or length: one beyond the address space (32-bit targets) as
/// the largest, past any data, as it is on 64-bit targets (where a delta decodes the same).
pub(crate) fn u64_at(data: &(impl Bytes + ?Sized), i: usize) -> Option<usize> {
    Some(usize::try_from(u64::from_le_bytes(data.read(i)?)).unwrap_or(usize::MAX))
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

/// Clips `(start, len)` executable segments in place to `[headers_end, len]` file ranges.
fn clip_segments(len: usize, (headers_end, mut segments): (usize, Vec<(usize, usize)>)) -> Vec<(usize, usize)> {
    segments.retain_mut(|(start, size)| {
        let s = (*start).max(headers_end);
        let e = s.saturating_add(*size).min(len);
        *start = s;
        *size = e;
        s < e
    });
    segments
}

/// The executable file ranges of an `AArch64` ELF or ARM64 Mach-O image, after its headers
/// (which the filter must leave as they are: the decoder reads them from its output).
pub(crate) fn code_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    if !crate::approx::is_arm64(data) {
        return Vec::new();
    }
    let found = if data[0] == 0x7f { elf_segments(data, true) } else { macho_segments(data) };
    found.map_or_else(Vec::new, |s| clip_segments(data.len(), s))
}

/// The end of the ELF and program headers, and the executable loadable segments.
/// When `protect_reads` is set (ARM64 in-place filter), the header end also covers every field
/// read from a program header so rewriting code cannot alter the fields the undo pass reads.
#[allow(clippy::type_complexity)]
fn elf_segments(data: &[u8], protect_reads: bool) -> Option<(usize, Vec<(usize, usize)>)> {
    let phoff = u64_at(data, 0x20)?;
    let (entsize, count) = (u16_at(data, 0x36)?, u16_at(data, 0x38)?);
    let end = phoff.checked_add(entsize.checked_mul(count)?)?.max(64);
    let mut read_end = end;
    let mut segments = Vec::new();
    for k in 0..count {
        let at = phoff + k * entsize;
        let kind = u32_at(data, at)?;
        read_end = read_end.max(at + 4);
        // PT_LOAD with PF_X.
        if kind == 1 {
            let flags = u32_at(data, at + 4)?;
            read_end = read_end.max(at + 8);
            if flags & 1 != 0 {
                let (off, len) = (u64_at(data, at + 8)?, u64_at(data, at + 32)?);
                read_end = read_end.max(at + 40);
                #[allow(clippy::disallowed_methods)] // at most 65,535: a 16-bit count of program headers
                segments.push((off, len));
            }
        }
    }
    Some((if protect_reads { read_end } else { end }, segments))
}

/// The end of the Mach-O header and load commands, and the executable segments.
#[allow(clippy::type_complexity)]
fn macho_segments(data: &[u8]) -> Option<(usize, Vec<(usize, usize)>)> {
    let count = usize::try_from(u32_at(data, 16)?).ok()?;
    let size = usize::try_from(u32_at(data, 20)?).ok()?;
    let mut end = size.saturating_add(32);
    let mut segments = Vec::new();
    let mut at = 32;
    for _ in 0..count.min(4096) {
        let cmd = u32_at(data, at)?;
        let len = usize::try_from(u32_at(data, at + 4)?).ok()?;
        end = end.max(at + 8);
        // LC_SEGMENT_64 with VM_PROT_EXECUTE in its initial protection.
        if cmd == 0x19 {
            let prot = u32_at(data, at + 60)?;
            end = end.max(at + 64);
            if prot & 4 != 0 {
                #[allow(clippy::disallowed_methods)] // at most 4,096 load commands
                segments.push((u64_at(data, at + 40)?, u64_at(data, at + 48)?));
            }
        }
        if len < 8 {
            break;
        }
        at = at.saturating_add(len);
    }
    Some((end, segments))
}

/// Rewrites the BL and ADRP fields in the code of `data` as absolute targets (`forward`) or
/// back as relative ones.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn arm64(data: &mut [u8], forward: bool) {
    // Each word once, rewritten as many times as ranges hold it (a field rewritten keeps its
    // instruction, so `c` times is `c` times its step): 65,535 program headers of one segment
    // walked the data once each (C24 sweep). By where the words the ranges hold start and end.
    // Both are multiples of 4 (bottom two bits 0): bit 0 is 0 at a start, 1 at an end (starts
    // first where they meet, so an empty aligned range never drops `held` below 0 and adjacent
    // ranges meet on an empty `start..start` interval).
    #[allow(clippy::disallowed_methods)] // two a range: 65,535 ELF program headers or 4,096 Mach-O commands at most
    let mut ends: Vec<u64> = code_ranges(data)
        .into_iter()
        .flat_map(|(start, end)| {
            let s = start.saturating_add(3) & !3;
            let e = (end & !3).max(s);
            [s as u64, e as u64 | 1]
        })
        .collect();
    ends.sort_unstable();
    let mut held = 0u32;
    for k in 0..ends.len() {
        held = if ends[k] & 1 == 0 { held + 1 } else { held - 1 };
        if held == 0 {
            continue;
        }
        let (start, end, c) = ((ends[k] & !1) as usize, ends.get(k + 1).map_or(0, |&e| (e & !1) as usize), held);
        for pc in (start..end).step_by(4) {
            let Some(v) = u32_at(data, pc) else { break };
            let w = if v >> 26 == 0x25 {
                let here = ((pc >> 2) as u32).wrapping_mul(c);
                let imm = if forward { v.wrapping_add(here) } else { v.wrapping_sub(here) };
                (v & 0xfc00_0000) | (imm & 0x03ff_ffff)
            } else if v & 0x9f00_0000 == 0x9000_0000 {
                let page = ((pc >> PAGE_BITS) as u32).wrapping_mul(c);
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
    if data.len() >= 20 && data[..4] == *b"\x7fELF" && data[4] == 2 && u16_at(data, 18) == Some(62) {
        elf_segments(data, false).map_or_else(Vec::new, |s| clip_segments(data.len(), s))
    } else {
        pe_code_sections(data).or_else(|| macho_x86_sections(data)).unwrap_or_default()
    }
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
                // Past the address space on 32-bit targets: past the data, as on 64-bit.
                let section = at.checked_add(72 + 80 * k)?;
                // S_ATTR_PURE_INSTRUCTIONS or S_ATTR_SOME_INSTRUCTIONS.
                if u32_at(data, section + 64)? & 0x8000_0400 != 0 {
                    let offset = usize::try_from(u32_at(data, section + 48)?).ok()?;
                    let end = offset.saturating_add(u64_at(data, section + 40)?).min(data.len());
                    if offset < end {
                        #[allow(clippy::disallowed_methods)] // one a section header of 80 bytes at most
                        ranges.push((offset, end));
                    }
                }
            }
        }
        if len < 8 {
            break;
        }
        at = at.saturating_add(len);
    }
    Some(ranges)
}

/// The file ranges of the executable sections of an x86-64 PE image.
fn pe_code_sections(data: &[u8]) -> Option<Vec<(usize, usize)>> {
    if data.get(..2)? != b"MZ" {
        return None;
    }
    // Inside the data (on 32-bit targets `pe + 4` could pass the address space; past the data
    // the next read fails the same way).
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok().filter(|&p| p < data.size())?;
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
                #[allow(clippy::disallowed_methods)] // at most 65,535: a 16-bit count of sections
                ranges.push((raw, end));
            }
        }
    }
    Some(ranges)
}

/// Opcodes taking a `ModRM` byte whose RIP-relative form (`mod` 0, `rm` 5) has a 32-bit
/// displacement right after it: moves, loads, arithmetic, calls and jumps through memory.
pub(crate) const RIP_OPS: [u8; 18] = [
    0x01, 0x03, 0x09, 0x0b, 0x21, 0x23, 0x29, 0x2b, 0x31, 0x33, 0x39, 0x3b, 0x63, 0x85, 0x89,
    0x8b, 0x8d, 0xff,
];
/// The same after 0x0F: SSE moves and widening loads.
pub(crate) const RIP_OPS_0F: [u8; 10] = [0x10, 0x11, 0x28, 0x29, 0x6f, 0x7f, 0xb6, 0xb7, 0xbe, 0xbf];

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

/// Where the targets of x86-64 references may lie, in the code's file positions: in x86-64 ELF
/// images to the end of the address range of their loadable segments, seen from the first
/// executable one (their data segments lie further from the code in memory than in the file,
/// and `.bss` past it: 15-23% of the references of Rust programs, 3-5% of Go's), at most
/// twice the data and 64 MiB on; else, and at least, the data's length. PE and Mach-O images
/// keep their data as far from the code in the file as in memory.
pub(crate) fn x86_target_end(data: &[u8]) -> usize {
    let image = || -> Option<usize> {
        if data.len() < 20 || data[..4] != *b"\x7fELF" || data[4] != 2 || u16_at(data, 18)? != 62 {
            return None;
        }
        let (phoff, size, count) = (u64_at(data, 0x20)?, u16_at(data, 0x36)?, u16_at(data, 0x38)?);
        let (mut code, mut end) = (None, 0u64);
        for k in 0..count {
            let at = phoff.checked_add(k * size)?;
            if u32_at(data, at)? != 1 {
                continue;
            }
            let field = |k: usize| data.read::<8>(at + 8 * k).map(u64::from_le_bytes);
            let (offset, address, memory) = (field(1)?, field(2)?, field(5)?);
            if code.is_none() && u32_at(data, at + 4)? & 1 != 0 {
                code = Some(address.wrapping_sub(offset));
            }
            end = end.max(address.saturating_add(memory));
        }
        Some(usize::try_from(end.checked_sub(code?)?).unwrap_or(usize::MAX))
    };
    let cap = data.len().saturating_mul(2).saturating_add(1 << 26);
    image().unwrap_or(0).min(cap).max(data.len())
}

/// Whether a 32-bit relative reference starts at `f` in x86-64 code: the field of a
/// `call`/`jmp` (E8/E9), a conditional jump (0F 80–8F) or a RIP-relative operand, told by the
/// opcode bytes before it alone (as Zucchini's rel32 finders scan, without decoding) and
/// kept when its target lies before `end` ([`x86_target_end`]).
#[inline(always)]
pub(crate) fn x86_field_at(data: &[u8], f: usize, end: usize) -> bool {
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
    let inside = (0..end as i64).contains(&target);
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
    if u16_at(data, pe.checked_add(4)?)? != 0x8664 {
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
    let header = pe.checked_add(24)?;
    if data.read(pe)? != *b"PE\0\0" {
        return None;
    }
    let (sections, optional) = (u16_at(data, pe + 6)?, u16_at(data, pe + 20)?);
    if optional < 120 + 8 * k {
        return None;
    }
    let table = header.checked_add(optional)?;
    let table_end = table.checked_add(40 * sections)?;
    if u16_at(data, header)? != 0x20b || usize::try_from(u32_at(data, header + 108)?).ok()? <= k {
        return None;
    }
    let rva = usize::try_from(u32_at(data, header + 112 + 8 * k)?).ok()?;
    let size = usize::try_from(u32_at(data, header + 116 + 8 * k)?).ok()?;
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
            .saturating_add(size)
            .min(raw.saturating_add(raw_size))
            .min(data.size());
        // The headers that locate the table must stay as they are.
        let start = start.max(table_end);
        (start < end).then_some((start, end))
    })
}

/// The virtual address range a PE32+ image is linked at: its preferred base and size.
pub(crate) fn pe_image(data: &[u8]) -> Option<(u64, u64)> {
    // Inside the data (on 32-bit targets `pe + 4` could pass the address space; past the data
    // the next read fails the same way).
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok().filter(|&p| p < data.size())?;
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

/// A section of a PE image ([`PeLayout`]): its address and the size of its file data, where
/// that is, and whether it holds code.
#[derive(Clone, Copy, Debug)]
struct PeSection {
    address: u32,
    raw: usize,
    raw_size: usize,
    code: bool,
}

/// What [`pe_unwind`] reads of an x86-64 PE image's headers: its sections, the file ranges of its
/// exception table and of the ranges it must leave as they are (the headers, the exception
/// table, the base relocations), and the file range its rewriting lies in: from the first
/// section without code that starts before the exception table's end to that end.
#[derive(Debug)]
pub(crate) struct PeLayout {
    sections: Vec<PeSection>,
    pdata: (usize, usize),
    fixed: Vec<(usize, usize)>,
    span: (usize, usize),
}

impl PeLayout {
    /// The file offset of `len` bytes at `rva`, if they lie in the file data of a section
    /// without code, ending no later than the exception table.
    fn at(&self, rva: u32, len: usize) -> Option<usize> {
        let s = self.sections.iter().find(|s| !s.code && rva >= s.address && ((rva - s.address) as usize) < s.raw_size)?;
        let at = s.raw + (rva - s.address) as usize;
        let end = at.checked_add(len)?;
        (end <= s.raw + s.raw_size && end <= self.pdata.1).then_some(at)
    }

    /// Whether the sections are few enough for the lookups [`PeLayout::at`] makes, each walking
    /// them: a few for each entry of the exception table, their count times the entries' within
    /// the span. Real images have tens of sections; 65,535 made each lookup walk them all (C25,
    /// Opus2 M1).
    fn few(&self) -> bool {
        self.sections.len().saturating_mul((self.pdata.1 - self.pdata.0) / 12) <= self.span.1 - self.span.0
    }
}

/// [`PeLayout`] of an x86-64 PE32+ image with an exception table.
fn pe_layout(data: &(impl Bytes + ?Sized)) -> Option<PeLayout> {
    let pdata = pdata_range(data)?;
    // Inside the data (on 32-bit targets `pe + 4` could pass the address space; past the data
    // the next read fails the same way).
    let pe = usize::try_from(u32_at(data, 0x3c)?).ok().filter(|&p| p < data.size())?;
    let (count, optional) = (u16_at(data, pe + 6)?, u16_at(data, pe + 20)?);
    let table = pe + 24 + optional;
    let mut sections = Vec::new();
    for k in 0..count {
        let at = table + 40 * k;
        let size = |k: usize| u32_at(data, at + k).and_then(|v| usize::try_from(v).ok());
        let (raw_size, raw) = (size(16)?, size(20)?);
        let raw_size = raw_size.min(data.size().saturating_sub(raw));
        #[allow(clippy::disallowed_methods)] // at most 65,535: a 16-bit count of sections
        sections.push(PeSection { address: u32_at(data, at + 12)?, raw, raw_size, code: u32_at(data, at + 36)? & 0x2000_0000 != 0 });
    }
    #[allow(clippy::disallowed_methods)] // three
    let mut fixed = vec![(0, table + 40 * count), pdata];
    #[allow(clippy::disallowed_methods)] // three
    fixed.extend(pe_directory(data, 5));
    let start = sections.iter().filter(|s| !s.code && s.raw_size > 0 && s.raw < pdata.1).map(|s| s.raw).min()?;
    Some(PeLayout { sections, pdata, fixed, span: (start.min(pdata.0), pdata.1) })
}

/// Sorts `keys` by their top 32 bits, keys with the same top bits in the order they came: a
/// radix sort, 3 passes of 11 bits (a comparison sort of the unwind data's keys was most of
/// [`pe_unwind`]'s time, at 8% of a level 1 decode).
#[allow(clippy::cast_possible_truncation)]
fn sort_by_high(keys: &mut Vec<u64>) {
    #[allow(clippy::disallowed_methods)] // as long as the keys held
    let mut other = vec![0u64; keys.len()];
    for shift in [32, 43, 54] {
        let mut counts = [0usize; 2048];
        for &k in keys.iter() {
            counts[(k >> shift) as usize & 2047] += 1;
        }
        if counts.contains(&keys.len()) {
            continue;
        }
        let mut at = 0;
        for c in &mut counts {
            (*c, at) = (at, at + *c);
        }
        for &k in keys.iter() {
            let slot = &mut counts[(k >> shift) as usize & 2047];
            other[*slot] = k;
            *slot += 1;
        }
        core::mem::swap(keys, &mut other);
    }
}

/// Whether the ranges `ranges` (few) lie apart from each other and from `fixed`, empty ones
/// aside.
fn apart(ranges: &[(usize, usize)], fixed: &[(usize, usize)]) -> bool {
    let overlap = |a: &(usize, usize), b: &(usize, usize)| a.0 < a.1 && b.0 < b.1 && a.0 < b.1 && b.0 < a.1;
    ranges.iter().enumerate().all(|(k, a)| ranges[k + 1..].iter().chain(fixed).all(|b| !overlap(a, b)))
}

/// Codes `word`, a reference that is 0 or an address, as its difference from `base` (`forward`),
/// or back, 0 staying 0 (the address `base` takes the code `0 - base` that no address has).
fn relative_nonzero(word: &mut [u8; 4], base: u32, forward: bool) {
    let v = u32::from_le_bytes(*word);
    let swapped = 0u32.wrapping_sub(base);
    let out = match (forward, v) {
        (_, 0) => 0,
        (true, v) if v == base => swapped,
        (true, v) => v.wrapping_sub(base),
        (false, v) if v == swapped => base,
        (false, v) => v.wrapping_add(base),
    };
    *word = out.to_le_bytes();
}

/// Rewrites the unwind data of an x86-64 PE image that the exception table names ([`pe_layout`])
/// so that functions that only moved read the same. Its unwind records, each once, by address,
/// for the first function naming it: per record whose handler data names a C++
/// (`__CxxFrameHandler3`) `FuncInfo` not named before, the `FuncInfo`'s unwind, try-block and
/// IP-to-state map offsets relative to its address, and in those maps the IPs, the unwind
/// actions and the catch handlers' addresses relative to the function's start; then each
/// record's handler and handler data words and a chained entry's words as steps from the
/// previous such record's (`forward`), or back: the records first, then the `FuncInfo`s in the
/// opposite order. Nothing is rewritten that overlaps another record, a `FuncInfo` header other
/// than its own (for the `FuncInfo`s and maps), the headers, the exception table or the base
/// relocations, so every record and `FuncInfo` is found again as it was. The exception table
/// must be as it is unfiltered.
#[inline(never)]
pub(crate) fn pe_unwound(data: &mut [u8], forward: bool) -> Result<(), Full> {
    match pe_layout(data) {
        Some(layout) => pe_unwind_in(data, 0, &layout, (forward, false), usize::MAX).map(drop),
        None => Ok(()),
    }
}

/// [`pe_unwound`] where its tables can be held.
#[cfg(test)]
fn pe_unwind(data: &mut [u8], forward: bool) {
    pe_unwound(data, forward).expect("tables held");
}

/// A `FuncInfo` [`pe_unwind`] rewrites: its file offset, its address and its function's start.
type PeInfo = (usize, u32, u32);

/// File ranges below 4 GiB by start, and the longest's length, for overlap queries; ranges
/// starting past 4 GiB make every query overlap.
struct Pieces(Vec<u64>, usize);

impl Pieces {
    /// The ranges of `keys` ([`Pieces::key`]), each once if `once`, else each at most twice: a
    /// third copy changes no answer (one equal to the range asked about is set aside, the other
    /// overlaps it), and copies of one range made every query near it walk them all (records
    /// at one file offset through many sections; C25, sweep W038).
    #[inline(never)]
    fn new(mut keys: Vec<u64>, once: bool) -> Self {
        sort_by_high(&mut keys);
        let copies = 2 - usize::from(once);
        let mut kept = 0;
        for k in 0..keys.len() {
            if kept < copies || keys[k] != keys[kept - copies] {
                keys[kept] = keys[k];
                kept += 1;
            }
        }
        keys.truncate(kept);
        #[allow(clippy::cast_possible_truncation)]
        let longest = keys.iter().map(|&k| k as u32 as usize).max().unwrap_or(0);
        Self(keys, longest)
    }

    /// The key of the range `(start, end)`: start and length.
    #[allow(clippy::cast_possible_truncation)]
    fn key((start, end): (usize, usize)) -> u64 {
        u32::try_from(start).map_or(u64::MAX, |v| u64::from(v) << 32 | (end - start) as u64)
    }

    /// Whether `(start, end)` overlaps a range held, apart from one equal to `own`.
    #[allow(clippy::cast_possible_truncation)]
    #[inline(never)]
    fn overlap(&self, (start, end): (usize, usize), own: Option<(usize, usize)>) -> bool {
        // Record pieces (<= 528 B) and FuncInfo headers (40 B) never have length `u32::MAX`, so
        // `self.1 == u32::MAX as usize` holds iff some range started at or above 2^32 (`u64::MAX`),
        // even when another piece starts at exactly 2^32 - 1 and sorts after it in `sort_by_high`.
        if self.1 == u32::MAX as usize {
            return true;
        }
        let k = self.0.partition_point(|&p| ((p >> 32) as usize) < end);
        let mut own = own;
        self.0[..k]
            .iter()
            .rev()
            .map(|&p| ((p >> 32) as usize, (p >> 32) as usize + (p as u32 as usize)))
            .take_while(|r| r.0.saturating_add(self.1) > start)
            .filter(|r| r.0 < r.1 && start < end && r.1 > start)
            .any(|r| own.take_if(|o| *o == r).is_none())
    }
}

/// The scratch [`pe_unwind_in`] takes for each byte of the exception table, a record in 12: a
/// key and its sort's copy (16 bytes, then 8 while the records are found), the record (32), its
/// piece's key and that sort's copy (16), the `FuncInfo` it may name, its header's key and copy and
/// its rewriting (24, 16 and 24 bytes): at most 104 bytes a record live at once. Only reading
/// (`dry`), after the names (C25: 9 before): the record, its piece's key, its `FuncInfo` and
/// header key (72 bytes), and room for that `FuncInfo`'s ranges, 20 keys of 8 bytes, and their
/// sort's copy: 392 bytes. Undoing it (the decoder's output) takes no such pass: 9 bytes
/// ([`PE_UNDO_SCRATCH`]).
pub(crate) const PE_UNWIND_SCRATCH: usize = 33;

/// [`PE_UNWIND_SCRATCH`] undoing the filter: 104 bytes a record at most (C26: the 33 of applying
/// it were charged both ways).
const PE_UNDO_SCRATCH: usize = 9;

/// [`pe_unwind`] on `data`, the file from offset `at` on, holding the span of `layout`, the
/// `FuncInfo`s rewriting at most `left` bytes (`usize::MAX`: any): false where they would rewrite
/// more (the data left part rewritten) or, with a limit, where its sections are many for its
/// exception table ([`PeLayout::few`]).
///
/// With `dry` (applying it, `forward`) the data is only read, before it is rewritten: too large
/// where a `FuncInfo` would rewrite its header or maps where another's lie or any range another
/// reads. Else each is rewritten once, as read then, the span at most in all. N `FuncInfo`s naming
/// one region rewrote it N times (C25, Opus2 M1); real images hold each `FuncInfo`'s maps apart
/// (their entries hold the addresses of its function).
#[allow(clippy::cast_possible_truncation)]
fn pe_unwind_in(data: &mut [u8], at: usize, layout: &PeLayout, (forward, dry): (bool, bool), mut left: usize) -> Result<bool, Full> {
    if (dry || left < usize::MAX) && !layout.few() {
        return Ok(false);
    }
    let word = |data: &[u8], k: usize| k.checked_sub(at).and_then(|k| u32_at(data, k)).unwrap_or(0);
    // The unwind records by address, each for the first function naming it: file offset, end
    // of the unwind codes, 0 / 8 / 12 bytes of handler or chained entry, the function's start.
    let mut keys: Vec<u64> = collected((layout.pdata.0..layout.pdata.1).step_by(12).enumerate().map(|(k, e)| u64::from(word(data, e + 8)) << 32 | k as u64))?;
    sort_by_high(&mut keys);
    keys.dedup_by_key(|k| *k >> 32);
    let mut records = with_room(keys.len())?;
    for key in keys {
        let (rva, first) = ((key >> 32) as u32, layout.pdata.0 + 12 * (key as u32 as usize));
        let Some(o) = layout.at(rva, 4) else { continue };
        let (flags, codes) = (data[o - at] >> 3, usize::from(data[o - at + 2]));
        let body = 4 + 2 * ((codes + 1) & !1);
        let extra = if flags & 3 != 0 { 8 } else if flags & 4 != 0 { 12 } else { 0 };
        #[allow(clippy::disallowed_methods)] // within the room made
        if layout.at(rva, body + extra).is_some() {
            records.push((o, o + body, extra, word(data, first)));
        } else {
            // Keep the 4-byte discovery header as a non-stepped blocking piece so forward
            // rewrites cannot alter `flags`/`codes` and admit a different record on inverse.
            records.push((o, o + 4, 0, 0));
        }
    }
    let pieces = Pieces::new(collected(records.iter().map(|r| Pieces::key((r.0, r.1 + r.2))))?, false);
    if !forward {
        record_steps(data, at, layout, (&records, &pieces), false);
    }
    // The FuncInfos the records name (all that could be, protected), each rewritten for the
    // first record naming it (FuncInfos follow their records in address order).
    let (headers, infos) = {
        // Room for every record's at once (not grown: [`PE_UNWIND_SCRATCH`]).
        #[allow(clippy::disallowed_methods)] // as many as the records at most, and smaller
        let mut named: Vec<(u32, usize, u32)> = Vec::with_capacity(records.len());
        #[allow(clippy::disallowed_methods)] // within the room made
        named.extend(records.iter().filter(|r| r.2 == 8).filter_map(|r| { let rva = word(data, r.1 + 4); Some((rva, layout.at(rva, 40)?, r.3)) }));
        #[allow(clippy::disallowed_methods)] // as many as the records at most, and smaller
        let headers = Pieces::new(named.iter().map(|n| Pieces::key((n.1, n.1 + 40))).collect(), true);
        let mut last = 0;
        #[allow(clippy::disallowed_methods)] // as many as the records at most, and smaller
        let mut infos: Vec<PeInfo> = Vec::with_capacity(named.len());
        #[allow(clippy::disallowed_methods)] // within the room made
        infos.extend(named.iter().filter_map(|&(rva, fo, begin)| {
            let first = rva > last && matches!(word(data, fo), 0x1993_0520..=0x1993_0522);
            last = last.max(rva);
            first.then_some((fo, rva, begin))
        }));
        (headers, infos)
    };
    // With `dry`, the ranges of each FuncInfo (room for 20 each: the maps and the header), which
    // must lie apart.
    let mut ranges = with_room(if dry { infos.len().saturating_mul(20) } else { 0 })?;
    let mut within = true;
    if forward {
        for &i in &infos {
            within &= pe_info(data, at, (layout, &pieces, &headers), i, (true, &mut left, dry.then_some(&mut ranges)));
        }
        if !dry {
            record_steps(data, at, layout, (&records, &pieces), true);
        }
    } else {
        for &i in infos.iter().rev() {
            within &= pe_info(data, at, (layout, &pieces, &headers), i, (false, &mut left, None));
        }
    }
    sort_by_high(&mut ranges);
    let mut end = 0;
    for k in ranges {
        let start = (k >> 32) as usize;
        within &= k != u64::MAX && start >= end;
        end = start + (k as u32 as usize);
    }
    Ok(within)
}

/// The `FuncInfo` `info` of [`pe_unwind`] rewritten (`forward`), or back, taking the bytes it
/// rewrites from `left`: its map offsets if its header overlaps no record, no other `FuncInfo`
/// header the records name, nor the fixed ranges; then, if they lie apart from each other and
/// from all of these, the maps' fields. False past `left`, the maps not rewritten. With `keys`,
/// nothing is rewritten: the keys of the ranges it reads and may rewrite go there (room made).
#[allow(clippy::cast_possible_truncation)]
fn pe_info(data: &mut [u8], at: usize, (layout, records, headers): (&PeLayout, &Pieces, &Pieces), (fo, rva, begin): PeInfo, (forward, left, keys): (bool, &mut usize, Option<&mut Vec<u64>>)) -> bool {
    let word = |data: &[u8], k: usize| k.checked_sub(at).and_then(|k| u32_at(data, k)).unwrap_or(0);
    let fields = |data: &mut [u8], range: (usize, usize), stride: usize, field: usize, base: u32| {
        relative_fields(&mut data[range.0 - at..range.1 - at], (stride, field), base, forward);
    };
    let header = (fo, fo + 40);
    if records.overlap(header, None) || headers.overlap(header, Some(header)) || !apart(&[header], &layout.fixed) {
        return true;
    }
    if !forward {
        fields(data, (fo + 8, fo + 32), 8, 0, rva);
    }
    // The maps (file range, entry size, field rewritten), and the try-block map's handler arrays.
    let count = |data: &[u8], k: usize| usize::try_from(word(data, fo + k)).unwrap_or(0).min(1 << 16);
    let mut maps = Vec::new();
    for (offset, n, size, field) in [(8, count(data, 4), 8, 4), (24, count(data, 20), 8, 0), (16, count(data, 12), 20, usize::MAX)] {
        if let Some(m) = layout.at(word(data, fo + offset), n * size) {
            #[allow(clippy::disallowed_methods)] // three
            maps.push((m, m + n * size, size, field));
        }
    }
    if let Some(&(m, end, _, _)) = maps.iter().find(|m| m.3 == usize::MAX) {
        for t in (m..end).step_by(20).take(16) {
            let handlers = usize::try_from(word(data, t + 12)).unwrap_or(0).min(1 << 16);
            if let Some(h) = layout.at(word(data, t + 16), 20 * handlers) {
                #[allow(clippy::disallowed_methods)] // 16 at most
                maps.push((h, h + 20 * handlers, 20, 12));
            }
        }
    }
    #[allow(clippy::disallowed_methods)] // 19 at most
    let mut ranges: Vec<(usize, usize)> = maps.iter().map(|m| (m.0, m.1)).collect();
    #[allow(clippy::disallowed_methods)] // 19 at most
    ranges.push(header);
    if let Some(keys) = keys {
        #[allow(clippy::disallowed_methods)] // within the room made: 20 at most
        keys.extend(ranges.iter().filter(|r| r.0 < r.1).map(|&r| Pieces::key(r)));
        return true;
    }
    let rewritten = apart(&ranges, &layout.fixed) && !maps.iter().any(|m| records.overlap((m.0, m.1), None) || headers.overlap((m.0, m.1), None));
    let maps = maps.iter().filter(|m| rewritten && m.3 != usize::MAX);
    let Some(rest) = left.checked_sub(maps.clone().fold(24usize, |n, m| n.saturating_add(m.1 - m.0))) else { return false };
    *left = rest;
    for &(start, end, size, field) in maps {
        fields(data, (start, end), size, field, begin);
    }
    if forward {
        fields(data, (fo + 8, fo + 32), 8, 0, rva);
    }
    true
}

/// The u32 at `field` of each `stride`-byte entry of `entries` coded relative to `base`
/// ([`relative_nonzero`], `forward`), or back.
#[inline(never)]
fn relative_fields(entries: &mut [u8], (stride, field): (usize, usize), base: u32, forward: bool) {
    for entry in entries.chunks_mut(stride) {
        if let Some(w) = entry.get_mut(field..).and_then(<[u8]>::first_chunk_mut::<4>) {
            relative_nonzero(w, base, forward);
        }
    }
}

/// The record words of [`pe_unwind`] as steps (`forward`), or back: those of each record (file
/// offset, end of the codes, words after them) apart from every other record and the fixed
/// ranges.
fn record_steps(data: &mut [u8], at: usize, layout: &PeLayout, (records, pieces): (&[(usize, usize, usize, u32)], &Pieces), forward: bool) {
    let mut last = [0u32; 5];
    for &(o, q, extra, _) in records {
        let piece = (o, q + extra);
        if extra == 0 || pieces.overlap(piece, Some(piece)) || !apart(&[piece], &layout.fixed) {
            continue;
        }
        let (first, n) = if extra == 8 { (0, 2) } else { (2, 3) };
        for k in 0..extra / 4 {
            if let Some(w) = data.get_mut(q + 4 * k - at..).and_then(<[u8]>::first_chunk_mut::<4>) {
                step_u32(w, &mut last[first + k % n], forward);
            }
        }
    }
}

/// Whether `data` is an x86-64 PE image with enough unwind records with handlers for
/// [`pe_unwind`], whose sections are few ([`PeLayout::few`]).
fn has_pe_unwind(data: &[u8]) -> bool {
    let Some(layout) = pe_layout(data).filter(|l| pdata_holds(l.pdata.1 - l.pdata.0) && l.few()) else { return false };
    let mut handlers = 0;
    let mut last = None;
    for e in (layout.pdata.0..layout.pdata.1).step_by(12) {
        let rva = u32_at(data, e + 8).unwrap_or(0);
        if last == Some(rva) {
            continue;
        }
        last = Some(rva);
        handlers += usize::from(layout.at(rva, 4).is_some_and(|o| data[o] >> 3 & 3 != 0));
        if handlers >= UNWIND_MIN_ENTRIES {
            return true;
        }
    }
    false
}

/// The PE tables and unwind data of an x86-64 PE image ([`pe_tables`], [`pe_unwind`]): the
/// unwind data first, while the exception table is as it is.
fn pe_all(data: &mut [u8], forward: bool) -> Result<(), Full> {
    if forward {
        pe_unwound(data, true)?;
        pe_tables(data, true);
        Ok(())
    } else {
        pe_tables(data, false);
        pe_unwound(data, false)
    }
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
            #[allow(clippy::disallowed_methods)] // at most 65,535: a 16-bit count of section headers
            ranges.push((offset, end));
        }
    }
    crate::sort_ranges(&mut ranges);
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
#[inline(never)]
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

/// Where the RELATIVE relocations of an ELF64 file may have their words ([`addends`]): its
/// relocation type for the machine (x86-64 8, `AArch64` 1027), the writable sections with data
/// (address, file offset, size; by address) and the section headers the words must keep apart
/// from.
#[derive(Debug)]
struct Relocated {
    kind: u64,
    sections: Vec<(u64, usize, usize)>,
    headers: (usize, usize),
    /// The end of the last word taken, from the end of the last RELA table on.
    last: usize,
}

impl Relocated {
    fn of(data: &(impl Bytes + ?Sized)) -> Option<Self> {
        let kind = match u16_at(data, 0x12)? {
            62 => 8,
            183 => 1027,
            _ => return None,
        };
        let after = rela_ranges(data).last()?.1;
        let (shoff, entsize, count) = (u64_at(data, 0x28)?, u16_at(data, 0x3a)?, u16_at(data, 0x3c)?);
        let headers = (shoff, shoff.checked_add(entsize * count)?);
        let mut sections = Vec::new();
        for header in (0..count).map(|k| shoff + k * entsize) {
            // SHF_WRITE; PROGBITS, INIT_ARRAY, FINI_ARRAY, PREINIT_ARRAY.
            if u64::from_le_bytes(data.read(header + 8)?) & 1 != 0 && matches!(u32_at(data, header + 4)?, 1 | 14..=16) {
                let (addr, offset, size) = (
                    u64::from_le_bytes(data.read(header + 0x10)?),
                    u64_at(data, header + 0x18)?,
                    u64_at(data, header + 0x20)?,
                );
                // In address order, as linkers write them (others are left out, without a sort).
                let apart = sections.last().is_none_or(|&(a, _, n): &(u64, usize, usize)| a + n as u64 <= addr);
                if apart && offset.checked_add(size).is_some_and(|e| e <= data.size()) && addr.checked_add(size as u64).is_some() {
                    #[allow(clippy::disallowed_methods)] // at most 65,535: a 16-bit count of section headers
                    sections.push((addr, offset, size));
                }
            }
        }
        Some(Self { kind, sections, headers, last: after })
    }

    /// The file offset of the word of RELA entry `entry` (plain) if it is a RELATIVE one whose
    /// word lies in a writable section, after the RELA tables and the last word taken and apart
    /// from the section headers; it is then taken.
    fn word(&mut self, entry: &[u8]) -> Option<usize> {
        let field = |k: usize| u64::from_le_bytes(*entry[k..].first_chunk().unwrap_or(&[0; 8]));
        if field(8) & 0xffff_ffff != self.kind {
            return None;
        }
        let addr = field(0);
        let k = self.sections.partition_point(|s| s.0 <= addr).checked_sub(1)?;
        let (start, offset, size) = self.sections[k];
        // Within the section first, whose offset and size the data holds: then the word's offset
        // cannot overflow (an address near 2^64 did in overflow-checked builds; council round 17,
        // Opus2 L1).
        if addr - start > size.checked_sub(8)? as u64 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)] // `addr - start <= size - 8 <= usize::MAX`
        let delta = (addr - start) as usize;
        let (at, end) = (offset + delta, offset + delta + 8);
        (at >= self.last && (end <= self.headers.0 || at >= self.headers.1))
            .then(|| {
                self.last = end;
                at
            })
    }
}

/// Codes each RELATIVE relocation's word of an ELF64 file ([`Relocated`]) as the difference
/// from its addend (`forward`), or back: GNU ld writes the addend there as well as in the
/// table, so that the word changes whenever its target moves (lld writes zeros there).
#[inline(never)]
pub(crate) fn addends(data: &mut [u8], forward: bool) {
    let Some(mut words) = Relocated::of(data) else { return };
    for (start, end) in rela_ranges(data) {
        for at in (start..end).step_by(24) {
            if let Some(word) = words.word(&data[at..at + 24]) {
                let addend = u64::from_le_bytes(*data[at + 16..].first_chunk().unwrap_or(&[0; 8]));
                addend_word(&mut data[word..word + 8], addend, forward);
            }
        }
    }
}

fn addend_word(word: &mut [u8], addend: u64, forward: bool) {
    let v = u64::from_le_bytes(*word.first_chunk().unwrap_or(&[0; 8]));
    word.copy_from_slice(&if forward { v.wrapping_sub(addend) } else { v.wrapping_add(addend) }.to_le_bytes());
}

/// Whether more of the RELATIVE relocations' words of `data` ([`Relocated`]) hold their addend
/// than zero, and at least [`RELA_MIN_ENTRIES`] do.
fn holds_addends(data: &[u8]) -> bool {
    let Some(mut words) = Relocated::of(data) else { return false };
    let (mut same, mut zero) = (0, 0);
    for (start, end) in rela_ranges(data) {
        for at in (start..end).step_by(24) {
            if let Some(word) = words.word(&data[at..at + 24]) {
                let v = data[word..word + 8].first_chunk().copied().map(u64::from_le_bytes);
                same += usize::from(v == data[at + 16..at + 24].first_chunk().copied().map(u64::from_le_bytes));
                zero += usize::from(v == Some(0));
            }
        }
    }
    same > zero && same >= RELA_MIN_ENTRIES
}

/// The unwind tables of an ELF64 file ([`unwind`]): the file offset of `.eh_frame_hdr`'s
/// table, its entries and the section's address, and the file range of `.eh_frame` and its
/// address (addresses to 32 bits: the tables' pointers are 32-bit offsets).
#[derive(Clone, Copy, Debug)]
struct Unwind {
    table: usize,
    entries: usize,
    table_addr: u32,
    frames: (usize, usize),
    frames_addr: u32,
}

#[cfg(feature = "std")]
impl Unwind {
    /// The file range from the first byte [`unwind`] may rewrite to the last.
    fn span(&self) -> (usize, usize) {
        (self.table.min(self.frames.0), (self.table + 8 * self.entries).max(self.frames.1))
    }
}

/// The file range and the address (low 32 bits) of the first section named `name` (with its
/// NUL) among the ELF64 section headers at `shoff` (`count` of `entsize` bytes), the names in
/// the file range `names`; none if it holds no data in the file.
pub(crate) fn elf_section(
    data: &(impl Bytes + ?Sized),
    (shoff, entsize, count): (usize, usize, usize),
    names: (usize, usize),
    name: &[u8],
) -> Option<(usize, usize, u32)> {
    let header = (0..count).map(|k| shoff + k * entsize).find(|&at| {
        u32_at(data, at)
            .and_then(|n| usize::try_from(n).ok()?.checked_add(names.0))
            .filter(|&n| n.checked_add(name.len()).is_some_and(|e| e <= names.1))
            .is_some_and(|n| name.iter().enumerate().all(|(k, &c)| data.read::<1>(n + k) == Some([c])))
    })?;
    let (offset, size) = (u64_at(data, header + 0x18)?, u64_at(data, header + 0x20)?);
    // Type 8: SHT_NOBITS.
    let end = offset.checked_add(size).filter(|&e| e <= data.size() && u32_at(data, header + 4) != Some(8))?;
    Some((offset, end, u32_at(data, header + 0x10)?))
}

/// The section headers of a little-endian ELF64 file (offset, entry size and count; entries of
/// at least 0x40 bytes, after the ELF header), the file range of their names and their own file
/// range, for [`elf_section`].
#[allow(clippy::type_complexity)]
pub(crate) fn elf_headers(data: &(impl Bytes + ?Sized)) -> Option<((usize, usize, usize), (usize, usize), (usize, usize))> {
    if data.read(0)? != *b"\x7fELF\x02\x01" {
        return None;
    }
    let (shoff, entsize, count, names) = (u64_at(data, 0x28)?, u16_at(data, 0x3a)?, u16_at(data, 0x3c)?, u16_at(data, 0x3e)?);
    let headers = (shoff, shoff.checked_add(entsize * count).filter(|&e| e <= data.size())?);
    if entsize < 0x40 || shoff < 0x40 || names >= count {
        return None;
    }
    let at = shoff + names * entsize;
    let (start, size) = (u64_at(data, at + 0x18)?, u64_at(data, at + 0x20)?);
    let names = (start, start.checked_add(size).filter(|&e| e <= data.size())?);
    Some(((shoff, entsize, count), names, headers))
}

/// The unwind tables of a little-endian ELF64 file, found through the section headers: a
/// `.eh_frame_hdr` of version 1 with a 32-bit PC-relative `.eh_frame` pointer, a 32-bit count
/// and a table of 32-bit offsets from its start, and an `.eh_frame`. Both sections must lie
/// apart from the ELF header (`0..0x40`), each other, the section headers and their names, which
/// the filter must leave as they are (the decoder reads them from its output).
fn unwind_tables(data: &(impl Bytes + ?Sized)) -> Option<Unwind> {
    let (sections, names, headers) = elf_headers(data)?;
    let (hdr, hdr_end, table_addr) = elf_section(data, sections, names, b".eh_frame_hdr\0")?;
    let (frames, frames_end, frames_addr) = elf_section(data, sections, names, b".eh_frame\0")?;
    let header: [u8; 12] = data.read(hdr)?;
    let apart = |a: (usize, usize), b: (usize, usize)| a.1 <= b.0 || b.1 <= a.0;
    let fixed = [headers, names, (0, 0x40)];
    let tables = [(hdr, hdr_end), (frames, frames_end)];
    if header[..4] != [1, 0x1b, 0x03, 0x3b]
        || hdr_end - hdr < 12
        || !apart(tables[0], tables[1])
        || !tables.iter().all(|&t| fixed.iter().all(|&f| apart(t, f)))
    {
        return None;
    }
    let entries = usize::try_from(u32_at(&header[..], 8)?).ok()?.min((hdr_end - hdr - 12) / 8);
    Some(Unwind { table: hdr + 12, entries, table_addr, frames: (frames, frames_end), frames_addr })
}

/// Whether `data` is an ELF64 file with enough unwind table entries for the unwind filter.
fn has_unwind(data: &[u8]) -> bool {
    unwind_tables(data).is_some_and(|u| u.entries >= UNWIND_MIN_ENTRIES && unwind_holds(u))
}

/// Rewrites the unwind tables of an ELF64 file ([`unwind_tables`]) so that functions that only
/// moved read the same: `.eh_frame_hdr`'s table of (code address, FDE) offsets as the steps
/// from the previous entry's, and in `.eh_frame` each FDE's CIE pointer as the CIE's offset in
/// the section, its code address as the difference from its entry's in that table, its code
/// length as the gap to the next entry's address, and its LSDA pointer as the step from the
/// previous FDE's LSDA (`forward`), or back. Its code addresses and lengths came to about half
/// of what `.eh_frame` added to deltas (light updates of Rust programs: 4-7% of the delta).
#[inline(never)]
pub(crate) fn unwind(data: &mut [u8], forward: bool) -> Result<(), Full> {
    match unwind_tables(data) {
        Some(u) => unwind_in(data, 0, u, forward),
        None => Ok(()),
    }
}

/// [`unwind`] on `data`, the file from offset `at` on, holding [`Unwind::span`] of `u`.
#[allow(clippy::cast_possible_truncation)]
fn unwind_in(data: &mut [u8], at: usize, u: Unwind, forward: bool) -> Result<(), Full> {
    let table = u.table - at..u.table - at + 8 * u.entries;
    let frames = u.frames.0 - at..u.frames.1 - at;
    let (table, frames) = two_ranges(data, table, frames);
    if !forward {
        table_steps(table, false);
    }
    let entry = |k: usize| u64::from(u.table_addr.wrapping_add(u32_at(&*table, 8 * k).unwrap_or(0)));
    // Sort only the FDE offsets and entry positions; addresses stay in the table.
    let mut keys: Vec<u64> = collected((0..u.entries).map(|k| {
        let frame = u.table_addr.wrapping_add(u32_at(&*table, 8 * k + 4).unwrap_or(0)).wrapping_sub(u.frames_addr);
        u64::from(frame) << 32 | k as u64
    }))?;
    keys.sort_unstable();
    let index = keys.into_iter().map(|key| {
        let k = key as u32 as usize;
        ((key >> 32) as u32, entry(k), (k + 1 < u.entries).then(|| entry(k + 1)))
    });
    frame_entries(frames, (u64::from(u.frames_addr), 0x1b), index, forward)?;
    if forward {
        table_steps(table, true);
    }
    Ok(())
}

/// `.eh_frame_hdr`'s table `table` as steps ([`unwind`]), or back.
fn table_steps(table: &mut [u8], forward: bool) {
    column_steps(table, 8, forward);
}

/// Each u32 of the `entry`-byte entries of `table` (at most 3 words each) as the step from the
/// same word of the entry before ([`step_u32`], `forward`), or back.
#[inline(never)]
fn column_steps(table: &mut [u8], entry: usize, forward: bool) {
    let mut last = [0u32; 3];
    for entry in table.chunks_exact_mut(entry) {
        for (word, last) in entry.as_chunks_mut::<4>().0.iter_mut().zip(&mut last) {
            step_u32(word, last, forward);
        }
    }
}

/// The disjoint ranges `a` and `b` of `data`, each mutable.
fn two_ranges(data: &mut [u8], a: core::ops::Range<usize>, b: core::ops::Range<usize>) -> (&mut [u8], &mut [u8]) {
    if a.end <= b.start {
        let (x, y) = data.split_at_mut(b.start);
        (&mut x[a], &mut y[..b.len()])
    } else {
        let (x, y) = data.split_at_mut(a.start);
        (&mut y[..a.len()], &mut x[b])
    }
}

/// An unsigned LEB128 value at `at` in `data` (at most 5 bytes, to 32 bits), and where it ends.
pub(crate) fn uleb(data: &[u8], at: usize) -> Option<(u32, usize)> {
    let (mut value, mut shift) = (0u32, 0);
    for (k, &b) in data.get(at..)?.iter().take(5).enumerate() {
        value |= u32::from(b & 0x7f).checked_shl(shift).unwrap_or(0);
        if b < 0x80 {
            return Some((value, at + k + 1));
        }
        shift += 7;
    }
    None
}

/// Whether the FDEs of the CIE `cie` (its bytes after the CIE id: version 1 or 3 and a `z`
/// augmentation) hold code addresses of pointer encoding `encoding` (`R`), and LSDA pointers
/// of that encoding too (`L`).
pub(crate) fn cie_pointers(cie: &[u8], encoding: u8) -> (bool, bool) {
    cie_encodings(cie).map_or((false, false), |(code, lsda)| (code == encoding, lsda == Some(encoding)))
}

/// The pointer encodings of the FDEs of the CIE `cie` ([`cie_pointers`]): their code addresses'
/// (`R`, 0 without) and their LSDA pointers' (`L`), if the augmentation reads to its end or to
/// both.
pub(crate) fn cie_encodings(cie: &[u8]) -> Option<(u8, Option<u8>)> {
    let version = *cie.first()?;
    let nul = 1 + cie.get(1..)?.iter().position(|&b| b == 0)?;
    let augmentation = &cie[1..nul];
    if !matches!(version, 1 | 3) || augmentation.first() != Some(&b'z') {
        return None;
    }
    // Code and data alignment, return address register, augmentation length.
    let mut at = uleb(cie, uleb(cie, nul + 1)?.1)?.1;
    at = if version == 1 { at + 1 } else { uleb(cie, at)?.1 };
    at = uleb(cie, at)?.1;
    let (mut code, mut lsda) = (0, None);
    for &c in &augmentation[1..] {
        let byte = *cie.get(at)?;
        match c {
            b'R' => code = byte,
            b'L' => lsda = Some(byte),
            b'P' => {
                at = match byte & 0xf {
                    0 | 4 | 0xc => at + 8,
                    2 | 0xa => at + 2,
                    3 | 0xb => at + 4,
                    1 | 9 => uleb(cie, at + 1)?.1 - 1,
                    _ => break,
                };
            }
            b'S' | b'B' => continue,
            _ => break,
        }
        at += 1;
    }
    Some((code, lsda))
}

/// A function of an unwind index ([`frame_entries`]): its FDE's offset in `.eh_frame`, its
/// address and the next function's, if any.
type Indexed = (u32, u64, Option<u64>);

/// The bytes a function takes at most in [`macho_in`]'s tables as they grow (doubled): its entry
/// of the index by FDE ([`Indexed`], the largest of them: 24 bytes where `u64` is 4-byte aligned,
/// as on i686, 32 where it is 8-byte aligned, as on wasm32 and arm32; 48 bytes taken for all
/// 32-bit targets let wasm32 and arm32 abort; council round 16, Neon M1).
const FUNCTION_BYTES: usize = 2 * size_of::<Indexed>();

// The other tables of a function are within it on every target: its entry of `info_functions`
// and its key by FDE, doubled.
const _: () = assert!(FUNCTION_BYTES >= 2 * size_of::<(u64, u32)>() && FUNCTION_BYTES >= 16);

/// The data whose tables [`Choice::holds`] always fit, functions a 4-byte entry at least of it:
/// 170 MiB on i686, 128 MiB on wasm32 and arm32.
const TABLES_HELD: usize = isize::MAX.unsigned_abs() / (FUNCTION_BYTES / 4);

#[cfg(all(test, feature = "std"))]
std::thread_local! {
    /// Test-only cap on [`Choice::holds`]'s [`TABLES_HELD`] bypass and ELF `.eh_frame` limit
    /// (`usize::MAX`: disabled), so unit tests can trigger post-`pre_unwind` capacity refusals
    /// inside `filter_in_place` and `encode_with_mut` without >170 MiB fixtures.
    static TEST_FRAME_CAP: core::cell::Cell<usize> = const { core::cell::Cell::new(usize::MAX) };
}

/// `index` by FDE offset, functions that name the same FDE in their order (sorting the offsets
/// with the positions, which the decoder's other sorts share, not the entries).
#[allow(clippy::cast_possible_truncation)]
fn by_frame(index: &[Indexed]) -> Result<impl Iterator<Item = Indexed> + '_, Full> {
    let mut keys: Vec<u64> = collected(index.iter().enumerate().map(|(k, e)| u64::from(e.0) << 32 | k as u64))?;
    keys.sort_unstable();
    Ok(keys.into_iter().map(move |key| index[key as u32 as usize]))
}

/// The FDEs of `.eh_frame` `frames` (at address `addr`) rewritten ([`unwind`]): those whose
/// CIE gives their pointers the encoding `encoding` (`1B`, 32-bit PC-relative, in ELF files;
/// `10`, 64-bit, in Mach-O images), their code addresses and lengths through the functions
/// of `index` (sorted by FDE offset) as they are unfiltered. Records are walked from the start
/// to a zero or 64-bit length or one that ends past the section.
fn frame_entries(frames: &mut [u8], address: (u64, u8), mut index: impl Iterator<Item = Indexed>, forward: bool) -> Result<(), Full> {
    frame_entries_in(frames, address, &mut index, forward)
}

#[inline(never)]
#[allow(clippy::cast_possible_truncation)]
fn frame_entries_in(frames: &mut [u8], (addr, encoding): (u64, u8), index: &mut dyn Iterator<Item = Indexed>, forward: bool) -> Result<(), Full> {
    let width = if encoding == 0x10 { 8 } else { 4 };
    let mask = u64::MAX >> (64 - 8 * width);
    let get = |data: &[u8], at: usize| {
        if width == 4 {
            u64::from(u32::from_le_bytes(data[at..at + 4].try_into().unwrap_or_default()))
        } else {
            u64::from_le_bytes(data[at..at + 8].try_into().unwrap_or_default())
        }
    };
    let put = |data: &mut [u8], at: usize, v: u64| {
        if width == 4 {
            data[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        } else {
            data[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
    };
    let mut index = index.peekable();
    let mut cies: Vec<(usize, (bool, bool))> = Vec::new();
    let mut last_lsda = 0u64;
    let mut at = 0;
    while let Some(length) = u32_at(frames, at) {
        let Some(end) = usize::try_from(length).ok().and_then(|l| (at + 4).checked_add(l)) else { break };
        if length == 0 || length == u32::MAX || end > frames.len() {
            break;
        }
        let (record, id_at) = (at, at + 4);
        at = end;
        let Some(id) = u32_at(frames, id_at).filter(|_| length >= 4) else { continue };
        if id == 0 {
            cies.grown((record, cie_pointers(&frames[id_at + 4..end], encoding)))?;
            continue;
        }
        // The CIE pointer (the distance back from its field) as the CIE's offset plus 1: the
        // swap of 0 and `k` keeps the value nonzero, so that FDEs stay apart from CIEs.
        let k = (id_at as u32).wrapping_add(1);
        let pointer = if forward { id } else { k.wrapping_sub(if id == k { 0 } else { id }) };
        let coded = if forward { Some(k.wrapping_sub(id)).filter(|&t| t != 0).unwrap_or(k) } else { pointer };
        frames[id_at..id_at + 4].copy_from_slice(&coded.to_le_bytes());
        let cie = id_at.checked_sub(pointer as usize).and_then(|c| cies.binary_search_by_key(&c, |c| c.0).ok());
        let Some((true, lsda)) = cie.map(|c| cies[c].1) else { continue };
        if end - record < 8 + 2 * width {
            continue;
        }
        let field = record + 8;
        let address = addr.wrapping_add(field as u64);
        while index.next_if(|e| (e.0 as usize) < record).is_some() {}
        if let Some((_, entry, next)) = index.next_if(|e| e.0 as usize == record) {
            let (v, length) = (get(frames, field), get(frames, field + width));
            let begin = (if forward { address.wrapping_add(v) } else { v.wrapping_add(entry) }) & mask;
            let coded = if forward { begin.wrapping_sub(entry) } else { begin.wrapping_sub(address) };
            put(frames, field, coded & mask);
            if let Some(next) = next {
                put(frames, field + width, next.wrapping_sub(begin).wrapping_sub(length) & mask);
            }
        }
        // The LSDA pointer, in the augmentation data after the code range.
        let Some((size, lsda_at)) = uleb(&frames[..end], field + 2 * width).filter(|_| lsda) else { continue };
        if (size as usize) < width || lsda_at + width > end {
            continue;
        }
        let (v, address) = (get(frames, lsda_at), addr.wrapping_add(lsda_at as u64));
        let plain = (if forward { address.wrapping_add(v) } else { v.wrapping_add(last_lsda) }) & mask;
        let coded = if forward { plain.wrapping_sub(last_lsda) } else { plain.wrapping_sub(address) };
        put(frames, lsda_at, coded & mask);
        last_lsda = plain;
    }
    Ok(())
}

/// The unwind tables of a thin 64-bit Mach-O image ([`macho_tables`]): the file range of
/// `__TEXT,__unwind_info`, that of `__TEXT,__eh_frame` and its address (if it has one), the
/// image's base address (the `__TEXT` segment's) and whether it is ARM64 code.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MachoUnwind {
    pub(crate) info: (usize, usize),
    pub(crate) frames: Option<(usize, usize, u64)>,
    pub(crate) base: u64,
    arm: bool,
    /// `__TEXT,__gcc_except_tab` ([`crate::callsite`]), apart from the other two.
    pub(crate) except: Option<(usize, usize, u64)>,
}

#[cfg(feature = "std")]
impl MachoUnwind {
    /// The file range from the first byte [`macho_tables`] may rewrite to the last.
    fn span(&self) -> (usize, usize) {
        self.frames.map_or(self.info, |(s, e, _)| (self.info.0.min(s), self.info.1.max(e)))
    }
}

/// The unwind tables of a thin 64-bit x86-64 or ARM64 Mach-O image, found through its
/// `LC_SEGMENT_64` commands (at most 4096 from offset 32, within `sizeofcmds`; one shorter
/// than 8 bytes ends the walk): the first `__TEXT` segment's address and the first sections
/// `__TEXT,__unwind_info` and `__TEXT,__eh_frame`, within the file, after the load commands
/// (which the filter must leave as they are) and apart from each other.
#[inline(never)]
pub(crate) fn macho_unwind_tables(data: &(impl Bytes + ?Sized)) -> Option<MachoUnwind> {
    const TEXT: [u8; 16] = *b"__TEXT\0\0\0\0\0\0\0\0\0\0";
    if data.read(0)? != [0xcf, 0xfa, 0xed, 0xfe] {
        return None;
    }
    let arm = match u32_at(data, 4)? {
        0x0100_000c => true,
        0x0100_0007 => false,
        _ => return None,
    };
    let count = usize::try_from(u32_at(data, 16)?).ok()?;
    let commands_end = usize::try_from(u32_at(data, 20)?).ok()?.checked_add(32).filter(|&e| e <= data.size())?;
    let (mut base, mut info, mut frames, mut except) = (None, None, None, None);
    let mut at = 32usize;
    for _ in 0..count.min(4096) {
        if at.checked_add(8).is_none_or(|e| e > commands_end) {
            break;
        }
        let (Some(cmd), Some(len)) = (u32_at(data, at), u32_at(data, at + 4).and_then(|l| usize::try_from(l).ok())) else { break };
        let Some(next) = at.checked_add(len).filter(|&e| len >= 8 && e <= commands_end) else {
            break;
        };
        if cmd == 0x19 && len >= 72 {
            if data.read::<16>(at + 8)? == TEXT && base.is_none() {
                base = Some(u64::from_le_bytes(data.read(at + 24)?));
            }
            let sections = usize::try_from(u32_at(data, at + 64)?).ok()?;
            for k in 0..sections.min((len - 72) / 80) {
                let section = at + 72 + 80 * k;
                let (name, segment) = (data.read::<16>(section)?, data.read::<16>(section + 16)?);
                let slot = match &name {
                    b"__unwind_info\0\0\0" if segment == TEXT => &mut info,
                    b"__eh_frame\0\0\0\0\0\0" if segment == TEXT => &mut frames,
                    b"__gcc_except_tab" if segment == TEXT => &mut except,
                    _ => continue,
                };
                if slot.is_none() {
                    let (address, size) = (u64::from_le_bytes(data.read(section + 32)?), u64_at(data, section + 40)?);
                    let offset = usize::try_from(u32_at(data, section + 48)?).ok()?;
                    let end = offset.checked_add(size).filter(|&e| e <= data.size() && offset >= commands_end)?;
                    *slot = Some((offset, end, address));
                }
            }
        }
        at = next;
    }
    let (start, end, _) = info?;
    let apart = |a: (usize, usize), b: (usize, usize)| a.1 <= b.0 || b.1 <= a.0;
    let frames = frames.filter(|f| apart((f.0, f.1), (start, end)));
    let except = except.filter(|x| apart((x.0, x.1), (start, end)) && frames.is_none_or(|f| apart((x.0, x.1), (f.0, f.1))));
    Some(MachoUnwind { info: (start, end), frames, base: base?, arm, except })
}

/// The file range of `__unwind_info`'s first-level index in `info` (12-byte entries: function
/// offset, second-level page offset, LSDA index offset), if it is of version 1 and the index
/// lies in it after the 28-byte header.
pub(crate) fn info_index(info: &[u8]) -> Option<(usize, usize)> {
    let field = |k: usize| u32_at(info, 4 * k).and_then(|v| usize::try_from(v).ok());
    let (start, count) = (field(5)?, field(6)?);
    let end = count.checked_mul(12)?.checked_add(start)?;
    (field(0)? == 1 && start >= 28 && end <= info.len()).then_some((start, end))
}

/// What [`info_pages`] rewrites in `__unwind_info` `info`: its common encodings, its
/// second-level pages (offset and kind), its LSDA index; none unless they and the headers that
/// locate them lie in `info` apart from each other and from the first-level index.
struct InfoLayout {
    commons: (usize, usize),
    pages: Vec<(usize, u32)>,
    lsda: (usize, usize),
}

/// [`InfoLayout`] of `info`, its first-level index `index` as it is unfiltered; none where it is
/// not one, [`Full`] where its lists cannot be held (apart: a layout that cannot be held is not
/// one that is absent, C21).
fn info_layout(info: &[u8], index: (usize, usize)) -> Result<Option<InfoLayout>, Full> {
    let field = |at: usize| u32_at(info, at).and_then(|v| usize::try_from(v).ok());
    let short = |at: usize| u16_at(info, at);
    let (Some(commons_at), Some(commons)) = (field(4), field(8)) else { return Ok(None) };
    let Some(commons) = commons.checked_mul(4).and_then(|c| c.checked_add(commons_at)).map(|end| (commons_at, end)) else { return Ok(None) };
    #[allow(clippy::disallowed_methods)] // three
    let mut ranges = vec![(0, 28), index, commons];
    let entries: Vec<usize> = collected((index.0..index.1).step_by(12))?;
    let mut pages = Vec::new();
    for &e in entries.iter().take(entries.len().saturating_sub(1)) {
        let Some(page) = field(e + 4) else { return Ok(None) };
        if page == 0 {
            continue;
        }
        let Some(kind) = u32_at(info, page) else { return Ok(None) };
        // A table: from `page` plus the 16-bit offset at `page + at`, the count at `page + n`.
        let table = |at: usize, n: usize, width: usize| -> Option<(usize, usize)> {
            let start = page.checked_add(short(page + at)?)?;
            Some((start, start.checked_add(width * short(page + n)?)?))
        };
        let added = || {
            Some(match kind {
                2 => ([(page, page.checked_add(8)?), table(4, 6, 8)?, (0, 0)], 2),
                3 => ([(page, page.checked_add(12)?), table(4, 6, 4)?, table(8, 10, 4)?], 3),
                _ => ([(page, page.checked_add(4)?), (0, 0), (0, 0)], 1),
            })
        };
        let Some((added, n)) = added() else { return Ok(None) };
        ranges.grown_from(added[..n].iter().copied())?;
        pages.grown((page, kind))?;
    }
    let (first, last) = match (entries.first(), entries.last()) {
        (Some(&a), Some(&b)) => match (field(a + 8), field(b + 8)) {
            (Some(first), Some(last)) => (first, last),
            _ => return Ok(None),
        },
        _ => (0, 0),
    };
    let Some(lsda) = first.checked_add(last.saturating_sub(first) / 8 * 8).map(|end| (first, end)) else { return Ok(None) };
    ranges.grown(lsda)?;
    // Every table lies in `info`, empty ones too (they are sliced as well).
    if ranges.iter().any(|r| r.1 > info.len()) {
        return Ok(None);
    }
    ranges.retain(|r| r.0 < r.1);
    crate::sort_ranges(&mut ranges);
    Ok(ranges.windows(2).all(|w| w[0].1 <= w[1].0).then_some(InfoLayout { commons, pages, lsda }))
}

/// The functions of `__unwind_info` `info` in index order, from `base`: address and compact
/// encoding, then the end of the last one (the index's last entry) with encoding 0.
fn info_functions(info: &[u8], base: u64) -> Result<Vec<(u64, u32)>, Full> {
    let mut functions = Vec::new();
    let Some(index) = info_index(info) else { return Ok(functions) };
    let Some(layout) = info_layout(info, index)? else { return Ok(functions) };
    let word = |at: usize| u32_at(info, at).unwrap_or(0);
    let short = |at: usize| u16_at(info, at).unwrap_or(0);
    let commons: Vec<u32> = collected((layout.commons.0..layout.commons.1).step_by(4).map(word))?;
    let mut pages = layout.pages.iter();
    for e in (index.0..index.1).step_by(12) {
        if word(e + 4) == 0 || e + 12 == index.1 {
            continue;
        }
        let Some(&(page, kind)) = pages.next() else { break };
        let start = u64::from(word(e));
        let (at, count) = (page + short(page + 4), short(page + 6));
        for k in 0..count {
            if kind == 3 {
                let v = word(at + 4 * k);
                let (codes, slot) = (page + short(page + 8), (v >> 24) as usize);
                let encoding = commons.get(slot).copied().unwrap_or_else(|| word(codes + 4 * (slot - commons.len())));
                functions.grown((base.wrapping_add(start + u64::from(v & 0xff_ffff)), encoding))?;
            } else if kind == 2 {
                functions.grown((base.wrapping_add(u64::from(word(at + 8 * k))), word(at + 8 * k + 4)))?;
            }
        }
    }
    if let Some(e) = index.1.checked_sub(12).filter(|&e| e >= index.0) {
        functions.grown((base.wrapping_add(u64::from(word(e))), 0))?;
    }
    Ok(functions)
}

/// The compact unwind encoding mode that points to an FDE (its offset in the low 24 bits).
const fn dwarf_mode(arm: bool) -> u32 {
    if arm { 0x0300_0000 } else { 0x0400_0000 }
}

/// Rewrites `__unwind_info` `info` ([`macho_tables`]): the first-level index's three offsets as
/// steps from the previous entry's, and, where [`info_layout`] holds, in the common encodings,
/// the pages' encodings and regular entries the FDE offsets of encodings that point to one as
/// steps from the previous such, the pages' function offsets as steps from the previous entry's
/// in the page (compressed entries: their low 24 bits), and the LSDA index's function and
/// LSDA offsets as steps (`forward`), or back.
fn info_pages(info: &mut [u8], arm: bool, forward: bool) -> Result<(), Full> {
    let Some(index) = info_index(info) else { return Ok(()) };
    let index_steps = |info: &mut [u8]| column_steps(&mut info[index.0..index.1], 12, forward);
    if !forward {
        index_steps(info);
    }
    if let Some(layout) = info_layout(info, index)? {
        let mode = dwarf_mode(arm);
        let mut last = 0u32;
        let mut encodings = |info: &mut [u8], (start, end): (usize, usize), stride: usize| {
            for at in (start..end).step_by(stride) {
                let Some(word) = info.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<4>) else { break };
                let v = u32::from_le_bytes(*word);
                if v & 0x0f00_0000 == mode {
                    step_low24(word, &mut last, forward);
                }
            }
        };
        encodings(info, layout.commons, 4);
        let short = |info: &[u8], at: usize| u16_at(info, at).unwrap_or(0);
        for &(page, kind) in &layout.pages {
            let (at, count) = (page + short(info, page + 4), short(info, page + 6));
            let mut function = 0u32;
            if kind == 3 {
                let codes = page + short(info, page + 8);
                encodings(info, (codes, codes + 4 * short(info, page + 10)), 4);
                for entry in info[at..at + 4 * count].as_chunks_mut::<4>().0 {
                    step_low24(entry, &mut function, forward);
                }
            } else if kind == 2 {
                encodings(info, (at + 4, at + 8 * count), 8);
                for entry in info[at..at + 8 * count].as_chunks_mut::<8>().0 {
                    let [offset, _] = entry.as_chunks_mut::<4>().0 else { break };
                    step_u32(offset, &mut function, forward);
                }
            }
        }
        column_steps(&mut info[layout.lsda.0..layout.lsda.1], 8, forward);
    }
    if forward {
        index_steps(info);
    }
    Ok(())
}

/// Codes the low 24 bits of `word` as their step from `last` (`forward`, modulo 2^24), or
/// back, as [`step_u32`] does; the top 8 bits stay.
fn step_low24(word: &mut [u8; 4], last: &mut u32, forward: bool) {
    let v = u32::from_le_bytes(*word);
    let low = v & 0xff_ffff;
    let plain = if forward { low } else { low.wrapping_add(*last) & 0xff_ffff };
    let coded = if forward { low.wrapping_sub(*last) & 0xff_ffff } else { plain };
    *word = ((v & 0xff00_0000) | coded).to_le_bytes();
    *last = plain;
}

/// Rewrites the unwind tables of a Mach-O image ([`macho_unwind_tables`]) so that functions
/// that only moved read the same: `__unwind_info` as [`info_pages`] does, and in `__eh_frame`
/// the FDEs (64-bit PC-relative pointers) as [`unwind`] does, each through the function whose
/// compact encoding points to it in `__unwind_info` and the one after it (`forward`), or back.
/// Undone `__unwind_info` first.
pub(crate) fn macho_tables(data: &mut [u8], forward: bool) -> Result<(), Full> {
    match macho_unwind_tables(data) {
        Some(m) => macho_in(data, 0, m, forward),
        None => Ok(()),
    }
}

/// [`macho_tables`] on `data`, the file from offset `at` on, holding [`MachoUnwind::span`] of `m`.
fn macho_in(data: &mut [u8], at: usize, m: MachoUnwind, forward: bool) -> Result<(), Full> {
    let info = m.info.0 - at..m.info.1 - at;
    let Some((start, end, addr)) = m.frames else {
        return info_pages(&mut data[info], m.arm, forward);
    };
    let frames = start - at..end - at;
    let (info, frames) = two_ranges(data, info, frames);
    if !forward {
        info_pages(info, m.arm, false)?;
    }
    let mode = dwarf_mode(m.arm);
    let functions = info_functions(info, m.base)?;
    let index: Vec<Indexed> = collected(functions.windows(2).filter(|w| w[0].1 & 0x0f00_0000 == mode).map(|w| (w[0].1 & 0xff_ffff, w[0].0, Some(w[1].0))))?;
    frame_entries(frames, (addr, 0x10), by_frame(&index)?, forward)?;
    if forward {
        info_pages(info, m.arm, true)?;
    }
    Ok(())
}

/// Whether `data` is a Mach-O image with enough functions in `__unwind_info` for its filter.
fn has_macho_unwind(data: &[u8]) -> bool {
    macho_unwind_tables(data)
        .filter(|m| macho_frames_hold(m) && data.get(m.info.0..m.info.1).is_some_and(|info| info_holds(info, false)))
        .and_then(|m| Some(info_functions(data.get(m.info.0..m.info.1)?, m.base).ok()?.len() > UNWIND_MIN_ENTRIES))
        .unwrap_or(false)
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
        .then(|| (at + offsets[4], count))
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
#[inline(never)]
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
        let Some(at) = at.checked_sub(start).filter(|&at| at >= free && k < count && at.checked_add(40).is_some_and(|end| end <= records)) else {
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

/// Bytes read through [`Reads`]: whether any lies in `over` (a table undone before they would
/// be read: none may change them).
#[cfg(feature = "std")]
struct Reads<'a, B: ?Sized> {
    data: &'a B,
    over: Option<(usize, usize)>,
    hit: core::cell::Cell<bool>,
}

#[cfg(feature = "std")]
impl<B: Bytes + ?Sized> Bytes for Reads<'_, B> {
    fn size(&self) -> usize {
        self.data.size()
    }

    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        if self.over.is_some_and(|(s, e)| at < e && s < at.saturating_add(N)) {
            self.hit.set(true);
        }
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
    Unwind(Unwind),
    Macho(MachoUnwind),
    /// The exception table and the unwind data of [`PE_UNWIND`] ([`Undo::pe`]).
    PeUnwind,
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
    /// The headers [`PE_UNWIND`] reads.
    pe: Option<PeLayout>,
    /// Where the new data's RELATIVE relocations' words may be ([`ADDENDS`]); the words of the
    /// RELA tables restored so far with their addends, and how many are restored.
    relocated: Option<Relocated>,
    words: Vec<(usize, u64)>,
    words_done: usize,
}

#[cfg(feature = "std")]
impl Undo {
    /// How `choice` is undone on the new data `data` (read from its headers), or `None` if it
    /// is only undone on the whole data: a filter other than the ELF, Mach-O and PE table ones
    /// and Go's function table, or tables that overlap.
    pub(crate) fn plan(choice: Choice, data: &(impl Bytes + ?Sized)) -> Option<Self> {
        let mut tables = Vec::new();
        let mut pe = None;
        // The ARM64 code is rewritten throughout: undone on the whole data.
        if choice.filter & ARM64_CODE != 0 {
            return None;
        }
        match table_filter(choice.filter) {
            0 => {}
            #[allow(clippy::disallowed_methods)] // at most 65,535: one a section header
            ELF_RELA => tables.extend(rela_ranges(data).into_iter().map(|(s, e)| (s, e, Table::Rela))),
            ELF_TABLES => {
                #[allow(clippy::disallowed_methods)] // at most 65,535: one a section header
                tables.extend(rela_ranges(data).into_iter().map(|(s, e)| (s, e, Table::Rela)));
                #[allow(clippy::disallowed_methods)] // one
                tables.extend(unwind_tables(data).map(|u| (u.span().0, u.span().1, Table::Unwind(u))));
                tables.sort_unstable_by_key(|t| t.0);
            }
            #[allow(clippy::disallowed_methods)] // one
            MACHO_TABLES => tables.extend(macho_unwind_tables(data).map(|m| (m.span().0, m.span().1, Table::Macho(m)))),
            PE_TABLES | PE_UNWIND => {
                // The whole data's undoing reads the exception table's (and, for PE_UNWIND, the
                // unwind data's) headers after restoring the base relocations: all are read here,
                // if those are none of these headers. When `PE_UNWIND` has an exception table but
                // no unwind layout (`pe_layout` is `None`), whole-output undoing still restores
                // `.pdata` via `pe_tables`, so schedule `Table::Pdata` here too.
                let relocations = pe_directory(data, 5);
                let reads = Reads { data, over: relocations, hit: core::cell::Cell::new(false) };
                let layout = (table_filter(choice.filter) == PE_UNWIND).then(|| pe_layout(&reads)).flatten();
                let pdata = if layout.is_none() { pdata_range(&reads) } else { None };
                if let Some((s, e)) = relocations {
                    if reads.hit.get() {
                        return None;
                    }
                    #[allow(clippy::disallowed_methods)] // one
                    tables.push((s, e, Table::Relocations));
                }
                if let Some(layout) = layout {
                    #[allow(clippy::disallowed_methods)] // one
                    tables.push((layout.span.0, layout.span.1, Table::PeUnwind));
                    pe = Some(layout);
                } else if let Some((s, e)) = pdata {
                    #[allow(clippy::disallowed_methods)] // one
                    tables.push((s, e, Table::Pdata));
                }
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
        // The words are restored after the tables that may share their bytes in the whole
        // data's undoing: here only if none does (nor Go's records).
        let relocated = if choice.filter & ADDENDS << 1 == 0 {
            None
        } else {
            let relocated = Relocated::of(data);
            let shared = relocated.as_ref().is_some_and(|r| {
                r.sections.iter().any(|&(_, start, len)| {
                    let k = tables.partition_point(|t| t.1 <= start);
                    tables.get(k).is_some_and(|t| t.0 < start + len)
                })
            });
            if shared || (relocated.is_some() && choice.filter & GO_FUNCS != 0) {
                return None;
            }
            relocated
        };
        Some(Self {
            tables,
            restored: 0,
            go,
            records: None,
            records_done: 0,
            last: [0; GO_STEPPED.len()],
            changed: 0..0,
            pe,
            relocated,
            words: Vec::new(),
            words_done: 0,
        })
    }

    /// Peak heap memory held across `advance` calls (`self.words` for ELF addends and
    /// `self.records` for Go function tables, growing by doubling).
    pub(crate) fn held_memory(&self) -> usize {
        let rela = if self.relocated.is_some() {
            self.tables
                .iter()
                .filter(|t| matches!(t.2, Table::Rela))
                .fold(0usize, |a, &(s, e, _)| a.saturating_add((e - s).saturating_mul(2)))
        } else {
            0
        };
        rela.saturating_add(self.go.map_or(0, |(_, count)| count.saturating_mul(24)))
    }

    /// The most of the new data [`Undo::advance`] leaves to restore before a segment's more is
    /// decoded: a table from its start (its end not decoded yet), Go's table with the tables
    /// in it, a word or a record.
    pub(crate) fn span(&self) -> usize {
        let table = self.tables.iter().map(|t| t.1 - t.0).max().unwrap_or(0);
        table.saturating_add(self.go.map_or(0, |(_, count)| count.saturating_add(1).saturating_mul(8))).saturating_add(64)
    }

    /// Restores what can be of `held`, the new data from `held_at` on as far as decoded (all
    /// of the data's `size` bytes when it ends there), and returns where the data still to
    /// restore starts (`usize::MAX`: none).
    pub(crate) fn advance(&mut self, held: &mut [u8], held_at: usize, size: usize, lim: crate::Lim<'_>) -> Result<usize, Error> {
        let decoded = held_at + held.len();
        let (mut from, mut to) = (usize::MAX, 0);
        let mut change = |s: usize, e: usize| (from, to) = (from.min(s), to.max(e));
        while let Some(&(s, e, table)) = self.tables.get(self.restored) {
            if e > decoded {
                break;
            }
            let scratch = if lim.limited() {
                match table {
                    Table::Unwind(u) => unwind_scratch(u),
                    Table::Macho(m) => macho_scratch(m, held.get(m.info.0.wrapping_sub(held_at)..m.info.1.wrapping_sub(held_at))),
                    Table::PeUnwind => self.pe.as_ref().map_or(0, |l| (l.pdata.1 - l.pdata.0).saturating_mul(PE_UNDO_SCRATCH)),
                    _ => 0,
                }
            } else {
                0
            };
            let _scratch = lim.take(scratch)?;
            change(s, e);
            let range = &mut held[s - held_at..e - held_at];
            match table {
                Table::Rela => {
                    rela_entries(range, false);
                    if let Some(relocated) = &mut self.relocated {
                        for entry in range.as_chunks::<24>().0 {
                            if let Some(word) = relocated.word(entry) {
                                self.words.grown((word, u64::from_le_bytes(*entry[16..].first_chunk().unwrap_or(&[0; 8]))))?;
                            }
                        }
                    }
                }
                Table::Pdata => pdata_entries(range, false),
                Table::Relocations => relocation_blocks(range, false),
                // Too large where their tables cannot be held (32-bit targets): the data is the
                // decoder's output, given up with them.
                Table::Unwind(u) => unwind_in(range, s, u, false)?,
                Table::Macho(m) => macho_in(range, s, m, false)?,
                Table::PeUnwind => {
                    if let Some(layout) = &self.pe {
                        pdata_entries(&mut range[layout.pdata.0 - s..layout.pdata.1 - s], false);
                        if !pe_unwind_in(range, s, layout, (false, false), layout.span.1 - layout.span.0)? {
                            return Err(Error::TooLarge);
                        }
                    }
                }
            }
            self.restored += 1;
        }
        // Go's table and records follow every table that starts before their end.
        let pending = self.tables.get(self.restored).map_or(usize::MAX, |t| t.0);
        let mut next = pending;
        while let Some(&(at, addend)) = self.words.get(self.words_done) {
            if at + 8 > decoded {
                next = next.min(at);
                break;
            }
            change(at, at + 8);
            addend_word(&mut held[at - held_at..at - held_at + 8], addend, false);
            self.words_done += 1;
        }
        if let Some((table, count)) = self.go {
            let end = table + 8 * (count + 1);
            if self.records.is_none() {
                if end <= decoded && end <= pending {
                    change(table, end);
                    let mut records = Vec::new();
                    go_entries(&mut held[table - held_at..end - held_at], count, size - end, false, |at| {
                        #[allow(clippy::disallowed_methods)] // one an 8-byte entry of the table held at most, half its size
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
        Ok(next)
    }
}

const fn unwind_scratch(u: Unwind) -> usize {
    u.entries.saturating_mul(16).saturating_add((u.frames.1 - u.frames.0).saturating_mul(6))
}

/// Whether [`macho_in`]'s tables for `__unwind_info` `info` fit in what a `Vec` holds: its
/// functions and their index by FDE, [`FUNCTION_BYTES`] a function as they grow (a function a
/// 4-byte entry at least: within [`TABLES_HELD`] of `info` always), and [`info_layout`]'s lists, 4
/// bytes a byte of the first-level index. Past it (32-bit targets) the tables [`info_layout`]
/// checks are counted: the section's length alone refused images whose tables were small
/// (council round 15, Sol L3; round 14's sweep: past it the index panicked).
fn info_holds(info: &[u8], stepped: bool) -> bool {
    info.len() <= TABLES_HELD || info_tables_hold(info, stepped)
}

/// [`info_holds`] past 170 MiB of `info`: its first-level index, and the functions its pages
/// hold (regular and compressed ones, as [`info_functions`] reads them), the index's page
/// offsets as steps where `stepped` (as the filter leaves them).
fn info_tables_hold(info: &[u8], stepped: bool) -> bool {
    let most = isize::MAX.unsigned_abs();
    info_index(info).is_none_or(|index| {
        let (mut page, mut functions) = (0u32, 0u64);
        for e in (index.0..index.1 - 12).step_by(12) {
            let v = u32_at(info, e + 4).unwrap_or(0);
            page = if stepped { page.wrapping_add(v) } else { v };
            let at = page as usize;
            if page != 0 && u32_at(info, at).is_some_and(|kind| kind & !1 == 2) {
                functions += u16_at(info, at + 6).unwrap_or(0) as u64;
            }
        }
        index.1 - index.0 <= most / 4 && functions < (most / FUNCTION_BYTES) as u64
    })
}

/// Whether [`frame_entries_in`]'s CIEs for `.eh_frame` (or `__eh_frame`) at `frames` fit in what
/// a `Vec` holds: 8 bytes a CIE of 8 bytes at least, doubled (32-bit targets: past 1 GiB they
/// panicked with "capacity overflow"; council round 15, Opus L2).
const fn frames_hold(frames: (usize, usize)) -> bool {
    frames.1 - frames.0 <= isize::MAX.unsigned_abs() / 2
}

/// Whether [`unwind_in`]'s tables for `u` fit in what a `Vec` holds: [`frames_hold`], and its
/// keys of `.eh_frame_hdr`'s table, 8 bytes an entry doubled as they grow (on 32-bit targets a
/// table past 1 GiB was not counted, and its keys aborted the in-place filter; council round 17,
/// Opus2 M3).
const fn unwind_holds(u: Unwind) -> bool {
    frames_hold(u.frames) && u.entries <= isize::MAX.unsigned_abs() / 16
}

/// [`frames_hold`] of a Mach-O image's `__eh_frame`, if it has one.
fn macho_frames_hold(m: &MachoUnwind) -> bool {
    m.frames.is_none_or(|f| frames_hold((f.0, f.1)))
}

/// Whether [`pe_unwind_in`]'s records for `.pdata` of `len` bytes fit in what a `Vec` holds:
/// 16 bytes a 12-byte entry (on 32-bit targets past 1.5 GiB, as [`info_holds`]).
const fn pdata_holds(len: usize) -> bool {
    len / 12 <= isize::MAX.unsigned_abs() / 16
}

/// The scratch [`macho_in`] takes on `m` (`info`: its `__unwind_info`, if at hand). With
/// `__eh_frame`, the functions and their index by FDE: at most 36 bytes a byte of
/// `__unwind_info` (a function a 4-byte entry), and 6 a byte of the frames. Without, only
/// [`info_pages`]: its pages' list and ranges, at most 16 bytes a byte of the first-level index
/// (a page for each 12-byte entry, three ranges of 16 bytes each, as they grow).
fn macho_scratch(m: MachoUnwind, info: Option<&[u8]>) -> usize {
    match (m.frames, info) {
        (None, Some(info)) => info_index(info).map_or(0, |(s, e)| (e - s).saturating_mul(16)),
        _ => (m.info.1 - m.info.0).saturating_mul(36).saturating_add(m.frames.map_or(0, |(s, e, _)| (e - s).saturating_mul(6))),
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
    /// `data` (the base: `side` 0, the new data: 1) with the filter applied (`forward`) or undone
    /// (compiled on 64-bit targets, where [`Full`] is uninhabited, and in tests, where [`Full`]
    /// can be injected and leaves `data` part rewritten).
    #[cfg(any(target_pointer_width = "64", test))]
    pub(crate) fn applied(self, data: &mut [u8], side: usize, forward: bool) -> Result<(), Full> {
        apply(self.filter, self.go[side], self.filter & ADDENDS << side != 0, data, forward, false)
    }

    /// [`Choice::applied`] where its tables can be held.
    #[cfg(test)]
    pub(crate) fn apply(self, data: &mut [u8], side: usize, forward: bool) {
        self.applied(data, side, forward).expect("tables held");
    }

    /// `data` (`side` 0 for base, 1 for new) with the filter applied (`forward`) or undone in
    /// place where its tables were already found to hold ([`Choice::holds`] after
    /// [`Choice::pre_unwind`]), or undoing a filtered buffer: only memory the system no longer
    /// gives can fail then, and that aborts, as it does anywhere (the caller's data must not be
    /// left part rewritten).
    pub(crate) fn apply_held(self, data: &mut [u8], side: usize, forward: bool) {
        self.apply_held_pre(data, side, forward, false);
    }

    #[inline(never)]
    fn apply_held_pre(self, data: &mut [u8], side: usize, forward: bool, pre_done: bool) {
        apply_or_abort(|| apply(self.filter, self.go[side], self.filter & ADDENDS << side != 0, data, forward, pre_done));
    }

    /// Runs any pass that precedes the unwind pass (`ELF_TABLES` forward: `go_funcs`, `addends`,
    /// `rela`; `MACHO_TABLES` forward: `go_funcs`; `ELF_TABLES | ARM64_CODE` inverse: `arm64`),
    /// or rolls it back when `undo`.
    #[inline(never)]
    fn pre_unwind(self, data: &mut [u8], side: usize, forward: bool, undo: bool) -> bool {
        let table = table_filter(self.filter);
        if forward && (table == ELF_TABLES || (table == MACHO_TABLES && self.filter & GO_FUNCS != 0)) {
            apply_pre(self.filter, self.go[side], self.filter & ADDENDS << side != 0, data, !undo);
            true
        } else if !forward && table == ELF_TABLES && self.filter & ARM64_CODE != 0 {
            arm64(data, undo);
            true
        } else {
            false
        }
    }

    /// Filters `base` in place (`side` 0, forward), reserving scratch from `lim` (keeping undo
    /// scratch held when `keep_undo`) and verifying [`Choice::holds`]. On `ELF_TABLES` and
    /// `MACHO_TABLES`, pre-unwind passes (`go_funcs`, `addends`, and for `ELF_TABLES` also
    /// `rela`) run first so `scratch` and `holds` see the post-pre tables and roll back on error,
    /// leaving `base` unchanged.
    #[cfg(any(feature = "std", feature = "containers", test))]
    #[inline(never)]
    pub(crate) fn filter_base<'a>(self, base: &mut [u8], lim: crate::Lim<'a>, keep_undo: bool) -> Result<crate::sync::Hold<'a>, Error> {
        let pre = self.pre_unwind(base, 0, true, false);
        let forward = self.scratch(base, lim, true);
        let undo = if keep_undo && forward > 0 { self.scratch(base, lim, false) } else { 0 };
        let held = match lim.hold(forward).and_then(|h| self.holds(base, 0, true).map(|()| h)) {
            Ok(h) => h,
            Err(e) => {
                if pre {
                    self.pre_unwind(base, 0, true, true);
                }
                return Err(e);
            }
        };
        self.apply_held_pre(base, 0, true, pre);
        if forward > undo {
            held.give(forward - undo);
        }
        Ok(held)
    }

    /// Filters `data` (`side` 0 for base, 1 for new, forward) in place for the mutable encoder
    /// (no `max_memory` limit), returning `false` and leaving `data` unchanged where the filter
    /// does not hold or is not apart. On 64-bit non-test builds [`Full`] is uninhabited and
    /// `TABLES_HELD` exceeds any representable address space, so only `PE_UNWIND` can refuse
    /// (`Choice::apart`); on 32-bit targets and in tests, [`Choice::pre_unwind`] runs first so
    /// [`Choice::holds`] checks the post-pre unwind tables and rolls back on refusal.
    pub(crate) fn filter_in_place(self, data: &mut [u8], side: usize) -> bool {
        #[cfg(all(target_pointer_width = "64", not(test)))]
        {
            if !self.apart(data, side) {
                return false;
            }
            self.apply_held(data, side, true);
            true
        }
        #[cfg(any(not(target_pointer_width = "64"), test))]
        {
            let pre = self.pre_unwind(data, side, true, false);
            if self.holds(data, side, true).is_err() {
                if pre {
                    self.pre_unwind(data, side, true, true);
                }
                return false;
            }
            self.apply_held_pre(data, side, true, pre);
            true
        }
    }

    /// Applies (`forward`) or undoes the filter on `data` (`side` 0 for base, 1 for new),
    /// reserving the filter's scratch memory from `lim` when a limit is set; too large where its
    /// tables are more than a `Vec` holds or it is not apart ([`Choice::holds`]), where undoing
    /// it the PE unwind data's `FuncInfos` rewrite more than its span, or where a growth fails
    /// (the data, a copy or the decoder's output, given up).
    #[inline(never)]
    pub(crate) fn apply_limited(self, data: &mut [u8], side: usize, forward: bool, lim: crate::Lim<'_>) -> Result<(), Error> {
        let pre = self.pre_unwind(data, side, forward, false);
        let _held = match lim.take(self.scratch(data, lim, forward)).and_then(|h| self.holds(data, side, forward).map(|()| h)) {
            Ok(h) => h,
            Err(e) => {
                if pre {
                    self.pre_unwind(data, side, forward, true);
                }
                return Err(e);
            }
        };
        // Undone (the decoder's output), the PE unwind data's FuncInfos rewrite its span at most:
        // they do where they lie apart, as the encoder found them (C25, Opus2 M1). As `apply`.
        if !forward && table_filter(self.filter) == PE_UNWIND {
            pe_tables(data, false);
            if let Some(l) = pe_layout(&*data)
                && !pe_unwind_in(data, 0, &l, (false, false), l.span.1 - l.span.0)?
            {
                return Err(Error::TooLarge);
            }
            if self.filter & GO_FUNCS != 0 {
                go_funcs(data, self.go[side], false);
            }
            return Ok(());
        }
        apply(self.filter, self.go[side], self.filter & ADDENDS << side != 0, data, forward, pre)?;
        Ok(())
    }

    /// Too large where the tables applying (`forward`) or undoing the filter on `data` (`side` 0
    /// for base, 1 for new) takes are more than a `Vec` holds ([`info_holds`], [`frames_hold`],
    /// [`pdata_holds`]), or where applying PE unwind is not apart ([`Choice::pe_holds`]): asked
    /// after [`Choice::pre_unwind`] (rolled back on refusal) and before the table pass runs, with
    /// the filter's scratch held, so that the caller's data is not left part rewritten (the
    /// in-place decoder did not ask; C20 sweep N3). `data` is returned unchanged.
    #[inline(never)]
    pub(crate) fn holds(self, data: &mut [u8], side: usize, forward: bool) -> Result<(), Error> {
        #[cfg(all(test, feature = "std"))]
        let cap = TEST_FRAME_CAP.with(core::cell::Cell::get);
        let holds = match table_filter(self.filter) {
            PE_UNWIND => self.pe_holds(data, side, forward),
            #[cfg(all(test, feature = "std"))]
            _ if data.len() <= TABLES_HELD.min(cap) => true,
            #[cfg(not(all(test, feature = "std")))]
            _ if data.len() <= TABLES_HELD => true,
            MACHO_TABLES => macho_unwind_tables(&*data).is_none_or(|m| macho_frames_hold(&m) && info_holds(&data[m.info.0..m.info.1], !forward)),
            #[cfg(all(test, feature = "std"))]
            ELF_TABLES => unwind_tables(&*data).is_none_or(|u| unwind_holds(u) && u.frames.1 - u.frames.0 <= cap),
            #[cfg(not(all(test, feature = "std")))]
            ELF_TABLES => unwind_tables(&*data).is_none_or(unwind_holds),
            _ => true,
        };
        if holds { Ok(()) } else { Err(Error::TooLarge) }
    }

    /// Whether applying the filter to `data` (`side` 0 for base, 1 for new) rewrites the PE
    /// unwind data once at most ([`pe_unwind_in`] `dry`; C25), and Go's function table, rewritten
    /// first, lies after it and does not introduce a PE unwind layout where none existed before
    /// it. `data` is returned unchanged.
    #[cfg(any(target_pointer_width = "64", test))]
    pub(crate) fn apart(self, data: &mut [u8], side: usize) -> bool {
        table_filter(self.filter) != PE_UNWIND || self.pe_holds(data, side, true)
    }

    /// [`Choice::holds`] for [`PE_UNWIND`].
    #[inline(never)]
    fn pe_holds(self, data: &mut [u8], side: usize, forward: bool) -> bool {
        match pe_layout(&*data) {
            Some(l) => {
                pdata_holds(l.pdata.1 - l.pdata.0)
                    && (!forward
                        || ((self.filter & GO_FUNCS == 0 || self.go[side] >= l.span.1)
                            && matches!(pe_unwind_in(data, 0, &l, (true, true), 0), Ok(true))))
            }
            None if forward && self.filter & GO_FUNCS != 0 => {
                // Filter 29: Go stepping first must not introduce a PE unwind layout where none
                // existed before it (which necessarily violates `go >= span.1`; council r28,
                // Astra F1). Always roll back Go so caller bytes stay unchanged.
                go_funcs(data, self.go[side], true);
                let ok = pe_layout(&*data).is_none();
                go_funcs(data, self.go[side], false);
                ok
            }
            None => true,
        }
    }

    /// The scratch memory applying (`forward`) or undoing the filter on `data` takes, with a limit.
    #[inline(never)]
    pub(crate) fn scratch(self, data: &[u8], lim: crate::Lim<'_>, forward: bool) -> usize {
        if !lim.limited() {
            return 0;
        }
        match table_filter(self.filter) {
            PE_UNWIND => pdata_range(data).map_or(0, |(s, e)| (e - s).saturating_mul(if forward { PE_UNWIND_SCRATCH } else { PE_UNDO_SCRATCH })),
            ELF_TABLES => unwind_tables(data).map_or(0, unwind_scratch),
            MACHO_TABLES => macho_unwind_tables(data).map_or(0, |m| macho_scratch(m, data.get(m.info.0..m.info.1))),
            _ => 0,
        }
    }

    /// `data` (`side` 0 for base, 1 for new) with the filter applied, where it holds and is apart.
    /// On 64-bit non-test targets [`Full`] is uninhabited and [`Choice::holds`] only refuses
    /// `PE_UNWIND`, so `apart` + `applied` matches [`Choice::apply_limited`] without linking
    /// decoder scratch paths into encoder-only builds; 32-bit targets and tests run
    /// [`Choice::apply_limited`] directly.
    pub(crate) fn filtered(self, data: &[u8], side: usize) -> Option<Vec<u8>> {
        #[allow(clippy::disallowed_methods)] // a copy of what is held
        let mut out = data.to_vec();
        #[cfg(all(target_pointer_width = "64", not(test)))]
        let ok = self.apart(&mut out, side) && self.applied(&mut out, side, true).is_ok();
        #[cfg(any(not(target_pointer_width = "64"), test))]
        let ok = self.apply_limited(&mut out, side, true, crate::Lim::none(usize::MAX)).is_ok();
        ok.then_some(out)
    }
}

/// The filter that may help `base` and `new` at `level`, if any: the DEX one for DEX files
/// (if `jvm`), else a table filter, with Go's function table if both are Go binaries, up to
/// the default level; above it the encoder adds Go's table after its own rules ([`with_go`]).
/// It was left out there when the approximate copies predicted moved offsets better (3 of 15
/// Go pairs larger at level 5, up to 4.8%, against the table filter alone); on today's codec
/// it is smaller at levels 4-6 on every Go tuning program (47 pairs, exec round 77).
pub(crate) fn choice(base: &[u8], new: &[u8], level: u8, jvm: bool) -> Option<Choice> {
    // Research: `NDT_NOFILTER=1` no filter (the deltas filters are weighed against).
    if crate::tune::get("NOFILTER", 0) == 1 {
        return None;
    }
    if jvm && crate::dex::is_dex(base) && crate::dex::is_dex(new) {
        return Some(Choice { filter: DEX_OFFSETS, go: [0; 2] });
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
/// never lost), the Mach-O one, the ELF one with the unwind tables or without, the ARM64 one
/// above the default level where there are no relocation tables ([`fallback`] then has the
/// unwind tables).
fn table_choice(base: &[u8], new: &[u8], level: u8) -> Option<u64> {
    let rela = crate::tune::get("RELA", 1) == 1 && has_rela(base) && has_rela(new);
    let arm64 = level > crate::DEFAULT_LEVEL && crate::approx::is_arm64(base) && crate::approx::is_arm64(new);
    // The ARM64 code with the ELF table filters from level 5, which code both and keep the
    // smaller (an encode more; level 4 is for faster encodes). Research: `NDT_ARMTAB=0` never.
    let code = level >= 5 && crate::tune::get("ARMTAB", 1) == 1;
    if [base, new]
        .iter()
        .all(|&d| pdata_range(d).is_some() || pe_directory(d, 5).is_some())
    {
        // The unwind data from the default level on: below it its passes over every function's
        // maps cost 12-15% of the decode (yazi 26.9.1 PE at level 1: 65M instructions a pass).
        let unwind = level >= crate::DEFAULT_LEVEL && crate::tune::get("UNWIND", 1) == 1;
        Some(if unwind && has_pe_unwind(base) && has_pe_unwind(new) { PE_UNWIND } else { PE_TABLES })
    } else if crate::tune::get("UNWIND", 1) == 1 && !arm64 && has_macho_unwind(base) && has_macho_unwind(new) {
        Some(MACHO_TABLES)
    } else if crate::tune::get("UNWIND", 1) == 1 && has_unwind(base) && has_unwind(new) && (rela || !arm64) {
        Some(ELF_TABLES | addend_bits(base, new, rela) | if arm64 && code { ARM64_CODE } else { 0 })
    } else if rela {
        Some(ELF_RELA | addend_bits(base, new, rela) | if arm64 && code { ARM64_CODE } else { 0 })
    } else if arm64 {
        Some(ARM64)
    } else {
        None
    }
}

/// [`ADDENDS`] for the sides whose RELATIVE relocations' words hold their addends, where both
/// have the relocation tables.
fn addend_bits(base: &[u8], new: &[u8], rela: bool) -> u64 {
    if !rela || crate::tune::get("ADDENDS", 1) != 1 {
        return 0;
    }
    (u64::from(holds_addends(base)) * ADDENDS) | (u64::from(holds_addends(new)) * (ADDENDS << 1))
}

/// `choice` with Go's function table added where both inputs are Go binaries and the format
/// allows the combination: above the default level, where [`choice`] leaves it out
/// ([`crate::Options`] levels 4-6, exec round 77).
pub(crate) fn with_go(choice: Option<Choice>, base: &[u8], new: &[u8]) -> Option<Choice> {
    if choice.is_some_and(|c| c.filter & GO_FUNCS != 0 || c.filter == DEX_OFFSETS) || !(executable(base) && executable(new)) {
        return choice;
    }
    let Some(go) = go_header(base).zip(go_header(new)).map(|(a, b)| [a, b]) else { return choice };
    let c = Choice { filter: choice.map_or(0, |c| c.filter) | GO_FUNCS, go };
    let mut v = Vec::new();
    write(c, &mut v);
    if split(&v).is_ok() { Some(c) } else { choice }
}

/// The filter whose delta `choice`'s must beat where it can lose, if not the plain delta: the
/// unwind tables' for ARM64 images that have them. The ARM64 filter wins after large code
/// changes, the unwind tables after small ones (zellij 0.45.1 at level 5: heavy update +1.8%
/// with the tables instead of it, light update -14%).
pub(crate) fn fallback(choice: Choice, base: &[u8], new: &[u8]) -> Option<Choice> {
    if choice.filter & ARM64_CODE != 0 {
        return Some(Choice { filter: choice.filter & !ARM64_CODE, go: [0; 2] });
    }
    // Go's function table with the ARM64 filter (which can lose), against that filter alone
    // rather than the plain delta: where the approximate copies predict the moved offsets,
    // the ARM64 filter alone won (fzf ARM64 0.74.4 -> 0.74.5 at level 4: 64,667 bytes against
    // 73,813 plain and 76,043 with the Go table). Research: `NDT_GOFB=0` against the plain delta.
    if choice.filter & GO_FUNCS != 0 && table_filter(choice.filter) == ARM64 && crate::tune::get("GOFB", 1) == 1 {
        return Some(Choice { filter: choice.filter & !GO_FUNCS, go: [0; 2] });
    }
    if choice.filter != ARM64 || crate::tune::get("UNWIND", 1) != 1 {
        None
    } else if has_unwind(base) && has_unwind(new) {
        Some(Choice { filter: ELF_TABLES, go: [0; 2] })
    } else if has_macho_unwind(base) && has_macho_unwind(new) {
        Some(Choice { filter: MACHO_TABLES, go: [0; 2] })
    } else {
        None
    }
}

/// Whether filter `filter` rewrites data that it can restore exactly (forward, then back).
pub(crate) const fn in_place(filter: u64) -> bool {
    matches!(table_filter(filter), ARM64 | ELF_RELA | PE_TABLES | ELF_TABLES | MACHO_TABLES | PE_UNWIND) || filter == GO_FUNCS
}

/// Whether filter `filter` never lost to the plain delta, so that none is coded to compare.
pub(crate) const fn never_lost(filter: u64) -> bool {
    filter & ARM64_CODE == 0 && matches!(table_filter(filter), ELF_RELA | PE_TABLES | ELF_TABLES | MACHO_TABLES | PE_UNWIND)
        || filter == GO_FUNCS
}

fn apply_or_abort(f: impl FnOnce() -> Result<(), Full>) {
    // The unit tests' failed growths stand for room past what a `Vec` holds, which `holds`
    // rules out: none here.
    #[cfg(all(test, feature = "std"))]
    let applied = crate::grow::faults::none(f);
    #[cfg(not(all(test, feature = "std")))]
    let applied = f();
    if applied.is_err() {
        alloc::alloc::handle_alloc_error(core::alloc::Layout::new::<u8>());
    }
}

#[inline(never)]
fn apply_pre(filter: u64, go: usize, with_addends: bool, data: &mut [u8], forward: bool) {
    let with_go = filter & GO_FUNCS != 0;
    let with_rela = matches!(table_filter(filter), ELF_RELA | ELF_TABLES);
    if forward {
        if with_go {
            go_funcs(data, go, true);
        }
        if with_addends {
            addends(data, true);
        }
        if with_rela {
            rela(data, true);
        }
    } else {
        if with_rela {
            rela(data, false);
        }
        if with_addends {
            addends(data, false);
        }
        if with_go {
            go_funcs(data, go, false);
        }
    }
}

/// `data` with filter `filter` applied (`forward`) or undone; Go's function table from the
/// header at `go`, the RELATIVE relocations' words first if `with_addends` ([`addends`]).
/// When `pre_done` is set, [`Choice::pre_unwind`] has already run the pre-unwind passes.
/// [`Full`] where the unwind tables' lists cannot be held (32-bit targets), the data left part
/// rewritten: [`Choice::apply_limited`] asks first where that must not happen.
#[inline(never)]
fn apply(filter: u64, go: usize, with_addends: bool, data: &mut [u8], forward: bool, pre_done: bool) -> Result<(), Full> {
    if forward && !pre_done {
        apply_pre(filter, go, with_addends, data, true);
    }
    if filter & ARM64_CODE != 0 && !forward && !pre_done {
        arm64(data, false);
    }
    match table_filter(filter) {
        ARM64 => arm64(data, forward),
        PE_TABLES => pe_tables(data, forward),
        PE_UNWIND => pe_all(data, forward)?,
        ELF_TABLES => unwind(data, forward)?,
        MACHO_TABLES => macho_tables(data, forward)?,
        _ => {}
    }
    if filter & ARM64_CODE != 0 && forward {
        arm64(data, true);
    }
    if !forward {
        apply_pre(filter, go, with_addends, data, false);
    }
    Ok(())
}

/// The filter of a filtered delta (with Go's function table: the header offsets in the base
/// and the new data after it) and the inner delta after them.
pub(crate) fn split(delta: &[u8]) -> Result<(Choice, &[u8]), Error> {
    let (filter, mut used) = crate::read_varint(delta)?;
    let with_go = filter & GO_FUNCS != 0;
    let valid = match filter & FLAGS {
        0 => (ARM64..=crate::callsite::CALL_SITES).contains(&filter) && !RETIRED.contains(&filter),
        GO_FUNCS => matches!(table_filter(filter), 0 | ARM64 | ELF_RELA | PE_TABLES | ELF_TABLES | MACHO_TABLES | PE_UNWIND),
        _ => (filter & ARM64_CODE == 0 || filter & GO_FUNCS == 0) && matches!(table_filter(filter), ELF_RELA | ELF_TABLES),
    };
    if !valid {
        // Retired, or kept for a later version (FORMAT.md, filter layer).
        return Err(Error::UnsupportedVersion);
    }
    trace!("filter", filter);
    let mut go = [0; 2];
    if with_go {
        for at in &mut go {
            let (v, n) = crate::read_varint(&delta[used..])?;
            // Past the address space (32-bit targets): past any data, as on 64-bit targets.
            *at = usize::try_from(v).unwrap_or(usize::MAX);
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
    /// An `.eh_frame_hdr` table past what its keys hold, 16 bytes an entry as they grow, does not
    /// hold (council round 17, Opus2 M3: only `.eh_frame` was counted).
    #[test]
    fn unwind_tables_past_what_their_keys_hold_do_not_hold() {
        let most = isize::MAX.unsigned_abs() / 16;
        let u = |entries| Unwind { table: 0, entries, table_addr: 0, frames: (0, 8), frames_addr: 0 };
        assert!(unwind_holds(u(most)) && !unwind_holds(u(most + 1)));
    }

    /// A RELA entry's address near 2^64 is no word, in overflow-checked builds too (it panicked
    /// adding it to its section's offset; council round 17, Opus2 L1).
    #[test]
    fn relocations_near_2_64_are_no_word() {
        let mut words = Relocated { kind: 8, sections: alloc::vec![(0, 16, 64)], headers: (0, 0), last: 0 };
        let mut entry = [0u8; 24];
        entry[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        entry[8] = 8;
        assert_eq!(words.word(&entry), None);
        entry[..8].copy_from_slice(&8u64.to_le_bytes());
        assert_eq!(words.word(&entry), Some(24));
    }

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

    /// Unwind tables past what a `Vec` holds: their filter is too large to undo and not chosen
    /// (32-bit targets: a Mach-O's index of functions past 170 MiB of `__unwind_info`, a PE's
    /// records past 1.5 GiB of `.pdata`; council round 14 sweep).
    #[test]
    fn unwind_tables_hold_within_a_vec() {
        assert!(info_holds(&[0; 64], true) && pdata_holds(12 << 20) && frames_hold((8, 8 + (1 << 20))));
        assert_eq!(pdata_holds(1537 << 20), usize::BITS > 32);
        assert_eq!(frames_hold((0, (1 << 30) + 8)), usize::BITS > 32);
        assert!(pdata_holds(isize::MAX.unsigned_abs() / 16 * 12 + 11) && frames_hold((0, isize::MAX.unsigned_abs() / 2)));
        // Past 170 MiB of `__unwind_info` its tables are counted: those of small images hold.
        let mut rng = Rng(7);
        for n in [70, 500] {
            let (d, _) = macho(&mut rng, false, n);
            let m = macho_unwind_tables(&d[..]).unwrap();
            assert!(info_tables_hold(&d[m.info.0..m.info.1], false));
        }
    }
    /// A Mach-O whose `__unwind_info` holds 72 M functions (1,100 compressed pages of 65,535
    /// entries, 288 MB): undoing its filter is too large and the encoder does not choose it
    /// (32-bit targets: its index by FDE doubled to 3 GiB and panicked with "capacity
    /// overflow"; council round 14 sweep). Address space for the image only: run alone
    /// (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "288 MB of address space, more before the fix: run alone"]
    fn unwind_info_past_what_a_vec_holds_is_too_large() {
        let (pages, per) = (1100usize, 65_535usize);
        let index = 32;
        let first = index + 12 * (pages + 1);
        let page = 12 + 4 * per;
        let info_len = first + pages * page;
        let (info_at, commands) = (4096usize, 72 + 2 * 80u32);
        let mut d = alloc::vec![0u8; info_at + info_len + 64];
        let put32 = |d: &mut [u8], at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        d[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        put32(&mut d, 4, 0x0100_0007);
        put32(&mut d, 16, 1);
        put32(&mut d, 20, commands);
        put32(&mut d, 32, 0x19);
        put32(&mut d, 36, commands);
        d[40..46].copy_from_slice(b"__TEXT");
        d[56..64].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        put32(&mut d, 96, 2);
        for (k, (name, at, len)) in [(&b"__unwind_info"[..], info_at, info_len), (b"__eh_frame", info_at + info_len, 64)].into_iter().enumerate() {
            let s = 104 + 80 * k;
            d[s..s + name.len()].copy_from_slice(name);
            d[s + 16..s + 22].copy_from_slice(b"__TEXT");
            d[s + 32..s + 40].copy_from_slice(&(0x1_0000_0000u64 + at as u64).to_le_bytes());
            d[s + 40..s + 48].copy_from_slice(&(len as u64).to_le_bytes());
            put32(&mut d, s + 48, at as u32);
        }
        // Version 1, one common encoding (an FDE's: every entry's), the index, the pages.
        for (k, v) in [1u32, 28, 1, 0, 0, index as u32, (pages + 1) as u32].into_iter().enumerate() {
            put32(&mut d, info_at + 4 * k, v);
        }
        put32(&mut d, info_at + 28, dwarf_mode(false));
        for p in 0..pages {
            let at = first + p * page;
            put32(&mut d, info_at + index + 12 * p + 4, at as u32);
            put32(&mut d, info_at + at, 3);
            d[info_at + at + 4..info_at + at + 8].copy_from_slice(&[12, 0, 0xff, 0xff]);
        }
        let filter = Choice { filter: MACHO_TABLES, go: [0; 2] };
        assert_eq!(filter.apply_limited(&mut d, 1, true, crate::Lim::none(usize::MAX)), Err(Error::TooLarge));
        assert!(!has_macho_unwind(&d));
    }

    /// The in-place decoder applies the filter through [`Choice::apply_limited`] as the others do
    /// (it did not ask whether the tables hold; C20 sweep N3): a small Mach-O image's filtered
    /// delta decodes in place as out of place, the base given back.
    #[cfg(any(feature = "std", feature = "containers"))]
    #[test]
    fn in_place_decodes_apply_the_filter_as_out_of_place() {
        let mut rng = Rng(11);
        let (base, choice) = macho(&mut rng, false, 70);
        let (new, _) = macho(&mut rng, false, 80);
        let mut delta = vec![FILTER_BYTE];
        write(choice, &mut delta);
        delta.extend(crate::encode_one(&choice.filtered(&base, 0).unwrap(), &choice.filtered(&new, 1).unwrap(), crate::Options::default()));
        let mut b = base.clone();
        assert_eq!(crate::decode_one_mut(&mut b, &delta, crate::Lim::none(usize::MAX)).as_ref(), Ok(&new));
        assert_eq!(b, base);
        assert_eq!(crate::decode_one(&base, &delta, crate::Lim::none(usize::MAX)), Ok(new));
    }

    /// The Mach-O of [`unwind_info_past_what_a_vec_holds_is_too_large`] as a base decoded in place
    /// (`decode_stream_mut`, the CLI's decode): too large, the base as it was (32-bit targets: the
    /// in-place decoder filtered it without asking whether its tables hold, and its index of
    /// functions doubled past what a `Vec` holds and panicked; C20 sweep N3). Run alone
    /// (`--ignored`).
    #[cfg(all(target_pointer_width = "32", any(feature = "std", feature = "containers")))]
    #[test]
    #[ignore = "288 MB of address space, more before the fix: run alone"]
    fn unwind_info_past_what_a_vec_holds_is_too_large_in_place() {
        let (pages, per) = (1100usize, 65_535usize);
        let index = 32;
        let first = index + 12 * (pages + 1);
        let page = 12 + 4 * per;
        let info_len = first + pages * page;
        let (info_at, commands) = (4096usize, 72 + 2 * 80u32);
        let mut d = alloc::vec![0u8; info_at + info_len + 64];
        let put32 = |d: &mut [u8], at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        d[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        put32(&mut d, 4, 0x0100_0007);
        put32(&mut d, 16, 1);
        put32(&mut d, 20, commands);
        put32(&mut d, 32, 0x19);
        put32(&mut d, 36, commands);
        d[40..46].copy_from_slice(b"__TEXT");
        d[56..64].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        put32(&mut d, 96, 2);
        for (k, (name, at, len)) in [(&b"__unwind_info"[..], info_at, info_len), (b"__eh_frame", info_at + info_len, 64)].into_iter().enumerate() {
            let s = 104 + 80 * k;
            d[s..s + name.len()].copy_from_slice(name);
            d[s + 16..s + 22].copy_from_slice(b"__TEXT");
            d[s + 32..s + 40].copy_from_slice(&(0x1_0000_0000u64 + at as u64).to_le_bytes());
            d[s + 40..s + 48].copy_from_slice(&(len as u64).to_le_bytes());
            put32(&mut d, s + 48, at as u32);
        }
        for (k, v) in [1u32, 28, 1, 0, 0, index as u32, (pages + 1) as u32].into_iter().enumerate() {
            put32(&mut d, info_at + 4 * k, v);
        }
        put32(&mut d, info_at + 28, dwarf_mode(false));
        for p in 0..pages {
            let at = first + p * page;
            put32(&mut d, info_at + index + 12 * p + 4, at as u32);
            put32(&mut d, info_at + at, 3);
            d[info_at + at + 4..info_at + at + 8].copy_from_slice(&[12, 0, 0xff, 0xff]);
        }
        let sum = |d: &[u8]| d.iter().fold(0u32, |h, &b| h.rotate_left(5) ^ u32::from(b));
        let before = sum(&d);
        let mut delta = vec![FILTER_BYTE];
        write(Choice { filter: MACHO_TABLES, go: [0; 2] }, &mut delta);
        delta.extend(crate::encode_one(&[], &[], crate::Options::default()));
        assert_eq!(crate::decode_one_mut(&mut d, &delta, crate::Lim::none(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(sum(&d), before);
    }

    /// Each growth of the unwind tables' filters (Mach-O, ELF, PE) failed in turn, as on a 32-bit
    /// target out of room ([`crate::grow::faults`]): the decoder gives the new data or
    /// `TooLarge`, in memory and streamed (in place the base is filtered only where its tables
    /// hold, and a growth failing after that aborts), and the encoder a delta that decodes back
    /// (fifty of its growths, spread); never other output (C21).
    #[cfg(feature = "std")]
    #[test]
    fn failed_growths_give_too_large_or_the_same_output() {
        use crate::grow::faults;
        let mut rng = Rng(5);
        let pairs = [
            (macho(&mut rng, false, 90), macho(&mut rng, false, 100)),
            (elf(&mut rng, false, true, false), elf(&mut rng, false, true, false)),
            (pe(&mut rng, false, true), pe(&mut rng, false, true)),
        ];
        let one = crate::DecodeOptions::default().threads(1);
        for ((base, choice), (new, _)) in pairs {
            let options = crate::Options::level(3).threads(1);
            let delta = crate::encode_with(&base[..], &new, options);
            assert_eq!(delta.first(), Some(&FILTER_BYTE), "{choice:?}: filtered");
            for streamed in [false, true] {
                let decode = || {
                    if streamed {
                        let mut out = Vec::new();
                        crate::decode_stream(&base[..], &delta[..], &mut out, one).map(|_| out).map_err(|e| e.get_ref().and_then(|e| e.downcast_ref::<Error>()).copied().unwrap_or(Error::Corrupt))
                    } else {
                        crate::decode_with(&base[..], &delta, one)
                    }
                };
                faults::fail(usize::MAX);
                assert_eq!(decode().as_ref(), Ok(&new));
                let (growths, _) = faults::seen();
                assert!(growths > 0, "{choice:?}: no growth");
                for k in 0..growths {
                    faults::fail(k);
                    let r = decode();
                    assert!(faults::seen().1, "{choice:?}: growth {k} not reached");
                    assert!(r.as_ref() == Ok(&new) || r == Err(Error::TooLarge), "{choice:?}, streamed {streamed}: growth {k} failed: {r:?}");
                }
            }
            faults::fail(usize::MAX);
            let _ = crate::encode_with(&base[..], &new, options);
            let (growths, _) = faults::seen();
            // Fifty of the encoder's growths, spread (each a whole encode).
            for k in (0..growths).step_by(growths.div_ceil(50)) {
                faults::fail(k);
                let delta = crate::encode_with(&base[..], &new, options);
                faults::fail(usize::MAX);
                assert_eq!(crate::decode(&base, &delta).as_ref(), Ok(&new), "{choice:?}: encoder growth {k} failed");
            }
        }
    }

    /// A range near 4 GiB overlaps as one below it (32-bit targets: its start plus the longest
    /// range's length wrapped, and the search stopped before it; C21 sweep).
    #[test]
    fn pieces_near_4_gib_overlap() {
        let top = (u32::MAX - 0xff) as usize;
        let pieces = Pieces::new(vec![Pieces::key((0, 0x200)), Pieces::key((top, top + 0xf0))], false);
        assert!(pieces.overlap((top + 0x80, top + 0xff), None));
    }

    /// A Go function record offset near 4 GiB is past the records, as on 64-bit targets, both
    /// ways (32-bit targets: the offset plus the record's 40 bytes wrapped past the check, and
    /// slicing the record panicked on a 108-byte file or delta; C21, Neon B2).
    #[test]
    fn go_record_offsets_near_4_gib_are_past_the_records() {
        // Go 1.20's header, one function, every table at 72; the function table (16 bytes: an
        // entry and the end), then 20 bytes of records.
        let mut d = vec![0u8; 108];
        d[..8].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        d[8..16].copy_from_slice(&1u64.to_le_bytes());
        for k in 3..8 {
            d[8 + 8 * k..16 + 8 * k].copy_from_slice(&72u64.to_le_bytes());
        }
        d[76..80].copy_from_slice(&0xFFFF_FFEBu32.to_le_bytes());
        assert_eq!(go_functab(&d[..], 0), Some((72, 1)));
        for forward in [true, false] {
            let mut e = d.clone();
            go_funcs(&mut e, 0, forward);
            assert_eq!(e[88..], d[88..], "forward {forward}");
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

    /// `.eh_frame_hdr` and `.eh_frame` at the end of `out` (taken as loaded at address
    /// `0x40_0000 + offset`) for about `n` functions, returning their file ranges: two CIEs
    /// (one with a personality and LSDAs), FDEs mostly in code order, the table in code order.
    fn unwind_sections(out: &mut Vec<u8>, n: usize, rng: &mut Rng) -> [(usize, usize); 2] {
        let addr = |at: usize| 0x40_0000 + at as u32;
        let mut code = 0x1000u32;
        let mut functions: Vec<(u32, u32, usize)> = (0..n)
            .map(|_| {
                code += 1 + rng.below(300) as u32;
                let f = (code, 1 + rng.below(900) as u32, rng.below(2));
                code += f.1;
                f
            })
            .collect();
        for _ in 0..n / 8 {
            let (a, b) = (rng.below(n), rng.below(n));
            functions.swap(a, b);
        }
        let hdr = out.len();
        out.resize(hdr + 12 + 8 * n, 0);
        let frames = out.len();
        let mut cies = Vec::new();
        for personality in [false, true] {
            cies.push(out.len());
            let mut cie = vec![0, 0, 0, 0, 1];
            cie.extend_from_slice(if personality { b"zPLR\0" } else { b"zR\0" });
            cie.extend_from_slice(&[1, 0x78, 16]);
            if personality {
                cie.extend_from_slice(&[7, 0x9b, 1, 2, 3, 4, 0x1b, 0x1b]);
            } else {
                cie.extend_from_slice(&[1, 0x1b]);
            }
            cie.extend(rng.filler(12));
            out.extend_from_slice(&(cie.len() as u32).to_le_bytes());
            out.extend_from_slice(&cie);
        }
        let mut table = Vec::new();
        for &(begin, length, cie) in &functions {
            let at = out.len();
            table.push((begin, addr(at)));
            let mut fde = (((at + 4 - cies[cie]) as u32).to_le_bytes()).to_vec();
            fde.extend_from_slice(&begin.wrapping_sub(addr(at + 8)).to_le_bytes());
            fde.extend_from_slice(&length.to_le_bytes());
            if cie == 1 {
                fde.push(4);
                fde.extend_from_slice(&(0x9000 + begin / 4).wrapping_sub(addr(at + 17)).to_le_bytes());
            } else {
                fde.push(0);
            }
            fde.extend(rng.filler(20));
            out.extend_from_slice(&(fde.len() as u32).to_le_bytes());
            out.extend_from_slice(&fde);
        }
        out.extend_from_slice(&[0; 4]);
        table.sort_unstable();
        put(out, hdr, &[1, 0x1b, 3, 0x3b]);
        put(out, hdr + 4, &(frames - hdr - 4).to_le_bytes()[..4]);
        put(out, hdr + 8, &(n as u32).to_le_bytes());
        for (k, (begin, fde)) in table.into_iter().enumerate() {
            put(out, hdr + 12 + 8 * k, &begin.wrapping_sub(addr(hdr)).to_le_bytes());
            put(out, hdr + 16 + 8 * k, &fde.wrapping_sub(addr(hdr)).to_le_bytes());
        }
        [(hdr, frames), (frames, out.len())]
    }

    /// An ELF64 image: two RELA tables among filler, Go's function table between them if
    /// `go`, the unwind tables after them if `unwind`, an x86-64 image's writable data with the
    /// RELA entries' words, most holding their addends, if `addends`, the section names and
    /// headers last; with the filter's choice.
    fn elf(rng: &mut Rng, go: bool, unwind: bool, addends: bool) -> (Vec<u8>, Choice) {
        let mut out = vec![0u8; 0x40];
        put(&mut out, 0, b"\x7fELF\x02\x01");
        if addends {
            put(&mut out, 0x12, &62u16.to_le_bytes());
        }
        out.extend(rng.filler(3000));
        let mut ranges = Vec::new();
        let mut header = 0;
        for k in 0..2 {
            let start = out.len();
            let mut offset = 0x1000u64;
            for _ in 0..if addends { 200 } else { 64 } + rng.below(300) {
                offset += 8 * rng.below(4) as u64;
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&(if rng.below(8) == 0 { 6u64 } else { 8 }).to_le_bytes());
                out.extend_from_slice(&(offset * 3).to_le_bytes());
            }
            ranges.push((start, out.len()));
            out.extend(rng.filler(5000));
            if k == 0 && go {
                header = go_table(&mut out, 50 + rng.below(200), rng);
                out.extend(rng.filler(5000));
            }
        }
        let mut writable = Vec::new();
        if addends {
            // Offsets 0x1000 on of the entries land in the data, a few past it.
            let start = out.len();
            out.extend(rng.filler(0x3000));
            let base = 0x40_0000 + start as u64 - 0x1000;
            for &(s, e) in &ranges {
                for at in (s..e).step_by(24) {
                    let offset = u64::from_le_bytes(out[at..at + 8].try_into().unwrap()) + base;
                    put(&mut out, at, &offset.to_le_bytes());
                    let word = (offset - 0x40_0000) as usize;
                    if rng.below(10) != 0 && word + 8 <= out.len() {
                        let addend = out[at + 16..at + 24].to_vec();
                        put(&mut out, word, &addend);
                    }
                }
            }
            writable.push((0, start, out.len(), 1));
            out.extend(rng.filler(500));
        }
        let mut sections: Vec<(u32, usize, usize, u32)> = ranges.into_iter().map(|(s, e)| (0, s, e, 4)).collect();
        let first_writable = sections.len();
        sections.extend(writable);
        if unwind {
            let [hdr, frames] = unwind_sections(&mut out, 64 + rng.below(300), rng);
            sections.extend([(1, hdr.0, hdr.1, 1), (15, frames.0, frames.1, 1)]);
        }
        let names = out.len();
        out.extend_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0.shstrtab\0");
        sections.push((25, names, out.len(), 3));
        let shoff = out.len();
        put(&mut out, 0x28, &(shoff as u64).to_le_bytes());
        put(&mut out, 0x3a, &0x40u16.to_le_bytes());
        put(&mut out, 0x3c, &(sections.len() as u16 + 1).to_le_bytes());
        put(&mut out, 0x3e, &(sections.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0u8; 0x40]);
        for (k, (name, start, end, kind)) in sections.into_iter().enumerate() {
            let mut section = [0u8; 0x40];
            put(&mut section, 0, &name.to_le_bytes());
            put(&mut section, 4, &kind.to_le_bytes());
            if addends && k == first_writable {
                put(&mut section, 8, &3u64.to_le_bytes());
            }
            put(&mut section, 0x10, &(0x40_0000 + start as u64).to_le_bytes());
            put(&mut section, 0x18, &(start as u64).to_le_bytes());
            put(&mut section, 0x20, &((end - start) as u64).to_le_bytes());
            put(&mut section, 0x38, &(if kind == 4 { 24u64 } else { 0 }).to_le_bytes());
            out.extend_from_slice(&section);
        }
        let tables = if unwind { ELF_TABLES } else { ELF_RELA };
        let tables = if addends { tables | ADDENDS << 1 } else { tables };
        let filter = if go { tables | GO_FUNCS } else { tables };
        (out, Choice { filter, go: [0, header] })
    }

    /// A PE32+ image, one section from 0x400 on its file offsets: Go's function table if `go`,
    /// the exception table, then the base relocations.
    /// Unwind data at the end of `out` (its file offsets taken as addresses) for functions
    /// starting at `begins`, returning each one's unwind record: records with and without
    /// handlers, some shared and some chained, C++ `FuncInfo`s (some shared by the next
    /// function, as funclets share them) with unwind, IP-to-state and try-block maps and
    /// handler arrays, and records whose handler has no data before the next record.
    fn pe_unwind_data(out: &mut Vec<u8>, begins: &[u32], rng: &mut Rng) -> Vec<u32> {
        let mut records = Vec::new();
        let mut info = 0u32;
        for (k, &begin) in begins.iter().enumerate() {
            if k > 0 && rng.below(6) == 0 {
                records.push(records[k - 1]);
                continue;
            }
            out.resize(out.len().next_multiple_of(4), 0);
            let at = out.len() as u32;
            records.push(at);
            let codes = rng.below(5);
            let kind = rng.below(8);
            let flags: u8 = match kind {
                0 if k > 0 => 4,
                1..=5 => 1,
                _ => 0,
            };
            out.extend_from_slice(&[1 | flags << 3, rng.below(20) as u8, codes as u8, 0]);
            out.extend((0..2 * ((codes + 1) & !1)).map(|_| rng.below(256) as u8));
            match flags {
                4 => {
                    for v in [begins[k - 1], begins[k - 1] + 16, records[k - 1]] {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                }
                1 => {
                    out.extend_from_slice(&(0x2000 + 0x10 * rng.below(3) as u32).to_le_bytes());
                    if kind == 5 {
                        continue;
                    }
                    if info != 0 && rng.below(3) == 0 {
                        out.extend_from_slice(&info.to_le_bytes());
                        continue;
                    }
                    info = (out.len() + 4) as u32;
                    out.extend_from_slice(&info.to_le_bytes());
                    let (states, ips, tries) = (1 + rng.below(6) as u32, 1 + rng.below(10) as u32, rng.below(3) as u32);
                    let maps = info + 40;
                    let fields = [0x1993_0522, states, maps, tries, maps + 8 * states, ips, maps + 8 * states + 20 * tries, 0, 0, 0];
                    for v in fields {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    for j in 0..states {
                        let action = if rng.below(3) == 0 { 0 } else { begin + 0x40 + 16 * j };
                        out.extend_from_slice(&j.wrapping_sub(1).to_le_bytes());
                        out.extend_from_slice(&action.to_le_bytes());
                    }
                    let handlers = maps + 8 * (states + ips) + 20 * tries;
                    for j in 0..tries {
                        for v in [j, j, j + 1, 1, handlers + 20 * j] {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                    for j in 0..ips {
                        out.extend_from_slice(&(begin + 4 * j * j).to_le_bytes());
                        out.extend_from_slice(&j.wrapping_sub(1).to_le_bytes());
                    }
                    for j in 0..tries {
                        for v in [0, 0x5000, 0, begin + 0x80 + j, 0x28] {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                _ => {}
            }
        }
        records
    }

    fn pe(rng: &mut Rng, go: bool, unwind: bool) -> (Vec<u8>, Choice) {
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
        let mut functions = Vec::new();
        let mut begin = 0x1000u32;
        for _ in 0..if unwind { 200 + rng.below(300) } else { rng.below(500) } {
            let end = begin + 1 + rng.below(300) as u32;
            functions.push((begin, end, 0x9000 + begin / 4));
            begin = end + rng.below(16) as u32;
        }
        if unwind {
            let begins: Vec<u32> = functions.iter().map(|f| f.0).collect();
            for (f, record) in functions.iter_mut().zip(pe_unwind_data(&mut out, &begins, rng)) {
                f.2 = record;
            }
        }
        let pdata = out.len();
        for (begin, end, record) in functions {
            for v in [begin, end, record] {
                out.extend_from_slice(&v.to_le_bytes());
            }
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
        let tables = if unwind { PE_UNWIND } else { PE_TABLES };
        let filter = if go { tables | GO_FUNCS } else { tables };
        (out, Choice { filter, go: [0, go_at] })
    }

    /// A thin Mach-O image (ARM64 if `arm`, else x86-64) of about `n` functions: one `__TEXT`
    /// segment at `0x1_0000_0000` with `__unwind_info` (compressed and regular pages, common and
    /// page encodings, some pointing to FDEs, an LSDA index) and `__eh_frame` (64-bit pointers,
    /// FDEs mostly in code order) among filler; with the filter's choice.
    #[allow(clippy::too_many_lines)]
    fn macho(rng: &mut Rng, arm: bool, n: usize) -> (Vec<u8>, Choice) {
        let base = 0x1_0000_0000u64;
        let commands = 72 + 2 * 80;
        let mut out = vec![0u8; 32 + commands];
        put(&mut out, 0, &[0xcf, 0xfa, 0xed, 0xfe]);
        put(&mut out, 4, &(if arm { 0x0100_000cu32 } else { 0x0100_0007 }).to_le_bytes());
        put(&mut out, 16, &1u32.to_le_bytes());
        put(&mut out, 20, &(commands as u32).to_le_bytes());
        put(&mut out, 32, &0x19u32.to_le_bytes());
        put(&mut out, 36, &(commands as u32).to_le_bytes());
        put(&mut out, 40, b"__TEXT");
        put(&mut out, 56, &base.to_le_bytes());
        put(&mut out, 96, &2u32.to_le_bytes());
        out.extend(rng.filler(3000));
        let mode = dwarf_mode(arm);
        // Functions: offset from the base, whether described by an FDE, whether with an LSDA.
        let mut code = 0x4000u32;
        let functions: Vec<(u32, bool, bool)> = (0..n)
            .map(|_| {
                code += 4 + 4 * rng.below(200) as u32;
                (code, rng.below(3) != 0, rng.below(4) == 0)
            })
            .collect();
        let end = code + 64;
        // `__eh_frame`, laid out first (the encodings name its FDEs), placed after the index.
        let mut order: Vec<usize> = (0..n).filter(|&k| functions[k].1).collect();
        for _ in 0..order.len() / 8 {
            let (a, b) = (rng.below(order.len()), rng.below(order.len()));
            order.swap(a, b);
        }
        let mut frames = Vec::new();
        let mut cies = [0usize; 2];
        for (c, cie) in cies.iter_mut().enumerate() {
            *cie = frames.len();
            let mut body = vec![0, 0, 0, 0, 1];
            if c == 1 {
                body.extend_from_slice(b"zPLR\0\x01\x78\x1e\x07\x9b\x01\x02\x03\x04\x10\x10");
            } else {
                body.extend_from_slice(b"zR\0\x01\x78\x1e\x01\x10");
            }
            body.extend(rng.filler(8));
            frames.extend_from_slice(&(body.len() as u32).to_le_bytes());
            frames.extend_from_slice(&body);
        }
        let mut fde_at = vec![0usize; n];
        let mut fixups = Vec::new();
        for &k in &order {
            let (offset, _, lsda) = functions[k];
            let at = frames.len();
            fde_at[k] = at;
            let length = functions.get(k + 1).map_or(end, |f| f.0) - offset - 4 * rng.below(2) as u32;
            let mut body = ((at + 4 - cies[usize::from(lsda)]) as u32).to_le_bytes().to_vec();
            fixups.push((at + 8, base + u64::from(offset)));
            body.extend_from_slice(&[0; 8]);
            body.extend_from_slice(&u64::from(length).to_le_bytes());
            if lsda {
                body.push(8);
                fixups.push((at + 25, base + 0x80_0000 + u64::from(offset / 2)));
                body.extend_from_slice(&[0; 8]);
            } else {
                body.push(0);
            }
            body.extend(rng.filler(12));
            frames.extend_from_slice(&(body.len() as u32).to_le_bytes());
            frames.extend_from_slice(&body);
        }
        frames.extend_from_slice(&[0; 4]);
        // `__unwind_info`: header, 3 common encodings, index, LSDA index, pages.
        let pages: Vec<&[(u32, bool, bool)]> = functions.chunks(40 + rng.below(40)).collect();
        let (commons, index) = (28, 40);
        let lsda_at = index + 12 * (pages.len() + 1);
        let lsdas: Vec<usize> = (0..n).filter(|&k| functions[k].2).collect();
        let mut info = vec![0u8; lsda_at + 8 * lsdas.len()];
        for (k, v) in [1, commons as u32, 3, 0, 0, index as u32, pages.len() as u32 + 1].iter().enumerate() {
            put(&mut info, 4 * k, &v.to_le_bytes());
        }
        for k in 0..3u32 {
            put(&mut info, commons + 4 * k as usize, &(0x0200_1000 + k).to_le_bytes());
        }
        for (j, &k) in lsdas.iter().enumerate() {
            put(&mut info, lsda_at + 8 * j, &functions[k].0.to_le_bytes());
            put(&mut info, lsda_at + 8 * j + 4, &(0x80_0000 + functions[k].0 / 2).to_le_bytes());
        }
        let mut first = 0;
        let mut lsda_count = 0;
        for (p, page) in pages.iter().enumerate() {
            let at = info.len();
            let entry = index + 12 * p;
            put(&mut info, entry, &page[0].0.to_le_bytes());
            put(&mut info, entry + 4, &(at as u32).to_le_bytes());
            put(&mut info, entry + 8, &((lsda_at + 8 * lsda_count) as u32).to_le_bytes());
            lsda_count += page.iter().filter(|f| f.2).count();
            let encoding = |k: usize| if functions[k].1 { mode | fde_at[k] as u32 } else { 0x0200_1000 + (k % 3) as u32 };
            if p % 3 == 2 {
                info.extend_from_slice(&2u32.to_le_bytes());
                info.extend_from_slice(&8u16.to_le_bytes());
                info.extend_from_slice(&(page.len() as u16).to_le_bytes());
                for (j, f) in page.iter().enumerate() {
                    info.extend_from_slice(&f.0.to_le_bytes());
                    info.extend_from_slice(&encoding(first + j).to_le_bytes());
                }
            } else {
                let local: Vec<usize> = (0..page.len()).filter(|&j| page[j].1).collect();
                let entries = 12;
                let codes = entries + 4 * page.len();
                info.extend_from_slice(&3u32.to_le_bytes());
                for v in [entries, page.len(), codes, local.len()] {
                    info.extend_from_slice(&(v as u16).to_le_bytes());
                }
                for (j, f) in page.iter().enumerate() {
                    let slot = local.iter().position(|&l| l == j).map_or((first + j) % 3, |l| 3 + l) as u32;
                    info.extend_from_slice(&((slot << 24) | (f.0 - page[0].0)).to_le_bytes());
                }
                for &j in &local {
                    info.extend_from_slice(&encoding(first + j).to_le_bytes());
                }
            }
            first += page.len();
        }
        let last = index + 12 * pages.len();
        put(&mut info, last, &end.to_le_bytes());
        put(&mut info, last + 8, &((lsda_at + 8 * lsdas.len()) as u32).to_le_bytes());
        let info_at = out.len();
        out.extend_from_slice(&info);
        out.extend(rng.filler(64));
        let frames_at = out.len();
        let frames_addr = base + frames_at as u64;
        for (at, target) in fixups {
            put(&mut frames, at, &target.wrapping_sub(frames_addr + at as u64).to_le_bytes());
        }
        out.extend_from_slice(&frames);
        out.extend(rng.filler(3000));
        for (k, (name, at, len)) in [(&b"__unwind_info"[..], info_at, info.len()), (b"__eh_frame", frames_at, frames.len())].into_iter().enumerate() {
            let section = 32 + 72 + 80 * k;
            put(&mut out, section, name);
            put(&mut out, section + 16, b"__TEXT");
            put(&mut out, section + 32, &(base + at as u64).to_le_bytes());
            put(&mut out, section + 40, &(len as u64).to_le_bytes());
            put(&mut out, section + 48, &(at as u32).to_le_bytes());
        }
        (out, Choice { filter: MACHO_TABLES, go: [0; 2] })
    }

    /// The PE unwind filter rewrites the unwind data and comes back, alone and with the PE tables.
    #[test]
    fn pe_unwind_data_comes_back() {
        let mut rng = Rng(0xbb67_ae85_84ca_a73b);
        for _ in 0..20 {
            let (plain, choice) = pe(&mut rng, false, true);
            assert!(has_pe_unwind(&plain));
            let mut data = plain.clone();
            pe_unwind(&mut data, true);
            assert_ne!(data, plain);
            pe_unwind(&mut data, false);
            assert_eq!(data, plain);
            choice.apply(&mut data, 1, true);
            choice.apply(&mut data, 1, false);
            assert_eq!(data, plain);
        }
    }

    /// A PE32+ image (one section without code, its addresses its file offsets) of `infos`
    /// functions, each with an unwind record naming a C++ `FuncInfo` of its own, all of whose
    /// IP-to-state maps are one map of `entries` entries (`shared`), or each its own part of it.
    fn pe_shared_maps(infos: usize, entries: usize, shared: bool) -> Vec<u8> {
        pe_sections(1, infos, entries, shared)
    }

    /// [`pe_shared_maps`] with `sections` sections, all but the last empty.
    fn pe_sections(sections: usize, infos: usize, entries: usize, shared: bool) -> Vec<u8> {
        let start = (0x148 + 40 * sections).next_multiple_of(0x400);
        let mut out = vec![0u8; start];
        put(&mut out, 0, b"MZ");
        out[0x3c] = 0x40;
        put(&mut out, 0x40, b"PE\0\0");
        put(&mut out, 0x44, &0x8664u16.to_le_bytes());
        put(&mut out, 0x46, &(sections as u16).to_le_bytes());
        out[0x54] = 0xf0;
        let header = 0x58;
        put(&mut out, header, &0x20bu16.to_le_bytes());
        out[header + 108] = 16;
        let map = out.len() as u32;
        for k in 0..entries as u32 {
            out.extend_from_slice(&(0x1000 + 4 * k).to_le_bytes());
            out.extend_from_slice(&k.to_le_bytes());
        }
        let per = (entries / infos) as u32;
        let mut functions = Vec::new();
        for k in 0..infos as u32 {
            let record = out.len() as u32;
            let info = record + 12;
            out.extend_from_slice(&[1 | 1 << 3, 0, 0, 0]);
            out.extend_from_slice(&0x2000u32.to_le_bytes());
            out.extend_from_slice(&info.to_le_bytes());
            let (ips, at) = if shared { (entries as u32, map) } else { (per, map + 8 * per * k) };
            for v in [0x1993_0522, 0, 0, 0, 0, ips, at, 0, 0, 0] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            functions.push((0x1000 + 16 * k, 0x1000 + 16 * k + 8, record));
        }
        let pdata = out.len();
        for (begin, end, record) in functions {
            for v in [begin, end, record] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        put(&mut out, header + 112 + 24, &(pdata as u32).to_le_bytes());
        let end = out.len();
        put(&mut out, header + 116 + 24, &((end - pdata) as u32).to_le_bytes());
        out.extend_from_slice(&[0; 64]);
        let size = (out.len() - start) as u32;
        for (k, v) in [size, start as u32, size, start as u32].iter().enumerate() {
            put(&mut out, header + 0xf0 + 40 * (sections - 1) + 8 + 4 * k, &v.to_le_bytes());
        }
        out
    }

    /// [`pe_sections`] as the filter leaves its records and `FuncInfo` headers: the records'
    /// words as steps, the map offsets relative to the `FuncInfo` (undone, the maps are found and
    /// rewritten).
    fn stepped(sections: usize, infos: usize, entries: usize, shared: bool) -> Vec<u8> {
        let mut d = pe_sections(sections, infos, entries, shared);
        let layout = pe_layout(&d[..]).unwrap();
        let mut last = [0u32; 2];
        for e in (layout.pdata.0..layout.pdata.1).step_by(12) {
            let record = layout.at(u32_at(&d[..], e + 8).unwrap(), 12).unwrap();
            let info = u32_at(&d[..], record + 8).unwrap();
            let map = layout.at(info, 40).unwrap() + 24;
            let offset = u32_at(&d[..], map).unwrap().wrapping_sub(info);
            put(&mut d, map, &offset.to_le_bytes());
            for (k, last) in last.iter_mut().enumerate() {
                let w = u32_at(&d[..], record + 4 + 4 * k).unwrap();
                put(&mut d, record + 4 + 4 * k, &w.wrapping_sub(*last).to_le_bytes());
                *last = w;
            }
        }
        d
    }

    /// The PE unwind data of `data` undone as the decoder's output is ([`Choice::apply_limited`],
    /// [`Undo::advance`]): within what its span holds.
    fn undone(data: &mut [u8]) -> bool {
        let layout = pe_layout(&*data).unwrap();
        pe_unwind_in(data, 0, &layout, (false, false), layout.span.1 - layout.span.0).unwrap()
    }

    /// Undoing the PE unwind data takes the scratch it took before C25 (9 bytes a byte of the
    /// exception table), not the 33 applying it takes for its read-only pass (C26): with a memory
    /// limit the decoder's output and streamed outputs are undone where they were.
    #[cfg(feature = "std")]
    #[test]
    fn undoing_pe_unwind_data_takes_its_own_scratch() {
        let choice = Choice { filter: PE_UNWIND, go: [0; 2] };
        let plain = pe_shared_maps(256, 1024, false);
        let (s, e) = pdata_range(&plain[..]).unwrap();
        let mut filtered = plain.clone();
        assert_eq!(choice.apply_limited(&mut filtered, 0, true, crate::Lim::none(usize::MAX)), Ok(()));
        let budget = crate::sync::Budget::new(12 * (e - s));
        let mem = crate::sync::Mem::root(&budget);
        let lim = mem.lim(usize::MAX);
        assert_eq!(choice.apply_limited(&mut plain.clone(), 0, true, lim), Err(Error::TooLarge));
        let mut undone = filtered.clone();
        assert_eq!(choice.apply_limited(&mut undone, 1, false, lim), Ok(()));
        assert_eq!(undone, plain);
        let mut streamed = filtered.clone();
        let mut undo = Undo::plan(choice, &streamed[..]).unwrap();
        let len = streamed.len();
        assert_eq!(undo.advance(&mut streamed, 0, len, lim).map(|done| done >= len), Ok(true));
        assert_eq!(streamed, plain);
    }

    /// `FuncInfo`s naming one map are not rewritten once each: the filter is not applied to them
    /// by the encoder, is refused applied to a base (before it is rewritten) and undone on the decoder's output
    /// past what the span holds, in time linear in the image (C25, Opus2 M1: n `FuncInfo`s
    /// rewrote one map of n entries n times). Apart, each its own part of the map, they are.
    #[test]
    fn funcinfos_naming_one_map_are_refused_in_linear_time() {
        let choice = Choice { filter: PE_UNWIND, go: [0; 2] };
        let lim = crate::Lim::none(usize::MAX);
        for (infos, entries) in [(64, 64), (256, 1024)] {
            let apart = pe_shared_maps(infos, entries, false);
            assert!(has_pe_unwind(&apart) && choice.holds(&mut apart.clone(), 0, true).is_ok());
            let mut d = apart.clone();
            assert_eq!(choice.apply_limited(&mut d, 0, true, lim), Ok(()));
            assert_ne!(d, apart);
            assert_eq!(choice.apply_limited(&mut d, 1, false, lim), Ok(()));
            assert_eq!(d, apart);
            let shared = pe_shared_maps(infos, entries, true);
            assert_eq!(choice.holds(&mut shared.clone(), 0, true), Err(Error::TooLarge));
            assert_eq!(choice.filtered(&shared, 1), None);
            let mut d = shared.clone();
            assert_eq!(choice.apply_limited(&mut d, 0, true, lim), Err(Error::TooLarge));
            assert_eq!(d, shared, "refused before it is rewritten");
            assert!(!undone(&mut stepped(1, infos, entries, true)));
            assert!(undone(&mut stepped(1, infos, entries, false)));
        }
        let time = |units: usize| {
            let shared = pe_shared_maps(128 * units, 8192 * units, true);
            let mut back = stepped(1, 128 * units, 8192 * units, true);
            let start = std::time::Instant::now();
            let _ = choice.apply_limited(&mut shared.clone(), 1, true, lim);
            let _ = undone(&mut back);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(1)).min().unwrap(), (0..3).map(|_| time(8)).min().unwrap());
        // 1,024 FuncInfos rewrote a map of 65,536 entries each, both ways: 64 times the work of 1 unit.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 1 unit, {eight:?} for 8");
    }

    /// An image of many sections for its exception table is not filtered and is refused, in time
    /// linear in it (C25, Opus2 M1: each lookup of a record or a map walked all 65,535 sections).
    #[test]
    fn pe_images_of_many_sections_for_their_entries_are_refused_in_linear_time() {
        let choice = Choice { filter: PE_UNWIND, go: [0; 2] };
        let lim = crate::Lim::none(usize::MAX);
        let few = pe_sections(16, 64, 64, false);
        assert!(has_pe_unwind(&few) && choice.holds(&mut few.clone(), 0, true).is_ok());
        let many = pe_sections(4096, 512, 512, false);
        assert!(!has_pe_unwind(&many));
        assert_eq!(choice.holds(&mut many.clone(), 0, true), Err(Error::TooLarge));
        assert!(!undone(&mut stepped(4096, 512, 512, false)));
        let time = |units: usize| {
            let image = pe_sections(1024 * units, 1024 * units, 1024 * units, false);
            let (mut forward, mut back) = (image.clone(), stepped(1024 * units, 1024 * units, 1024 * units, false));
            let start = std::time::Instant::now();
            let _ = has_pe_unwind(&image);
            let _ = choice.apply_limited(&mut forward, 1, true, lim);
            let _ = undone(&mut back);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(1)).min().unwrap(), (0..3).map(|_| time(8)).min().unwrap());
        // 8,192 records' lookups in 8,192 sections: 64 times the work of 1 unit.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 1 unit, {eight:?} for 8");
    }

    /// Pieces hold a range at most twice, with the same answers: copies made every query near
    /// them walk them all (C25, sweep W038: records at one file offset through many sections).
    #[test]
    fn pieces_hold_a_range_at_most_twice() {
        for copies in [1, 2, 3, 50] {
            let keys = |n: usize| [(0x100, 0x10c)].repeat(n).into_iter().chain([(0x90, 0xa0), (0x200, 0x210)]).map(Pieces::key).collect::<Vec<_>>();
            let pieces = Pieces::new(keys(copies), false);
            assert_eq!(pieces.0.len(), 2 + copies.min(2));
            for (range, own) in [((0x100, 0x10c), None), ((0x100, 0x10c), Some((0x100, 0x10c))), ((0x10c, 0x110), None), ((0xf0, 0x101), Some((0x100, 0x10c)))] {
                let naive = keys(copies).into_iter().map(|k| ((k >> 32) as usize, (k >> 32) as usize + (k as u32 as usize))).filter(|&r| r.0 < range.1 && range.0 < r.1);
                let mut set_aside = own;
                let want = naive.into_iter().any(|r| set_aside.take_if(|o| *o == r).is_none());
                assert_eq!(pieces.overlap(range, own), want, "{copies} copies, {range:?}");
            }
        }
        let time = |n: usize| {
            let pieces = Pieces::new([(0x100, 0x10c)].repeat(n).into_iter().chain([(0x10, 0x60)]).map(Pieces::key).collect(), false);
            let start = std::time::Instant::now();
            assert!((0..n).all(|k| !pieces.overlap((0x10c + k % 8, 0x120), None)));
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(4096)).min().unwrap(), (0..3).map(|_| time(32_768)).min().unwrap());
        // 32,768 queries each walking 32,768 copies: 64 times the work of 4,096.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 4,096, {eight:?} for 32,768");
    }

    /// The Mach-O filter finds the tables, makes the FDEs of functions that only moved read
    /// the same (code addresses 0), and comes back.
    #[test]
    fn macho_tables_come_back_and_moved_functions_read_the_same() {
        let mut rng = Rng(0x6a09_e667_f3bc_c908);
        for case in 0..20 {
            let n = 64 + rng.below(400);
            let (plain, choice) = macho(&mut rng, case % 2 == 0, n);
            assert!(has_macho_unwind(&plain));
            let mut data = plain.clone();
            choice.apply(&mut data, 1, true);
            assert_ne!(data, plain);
            let (start, end, _) = macho_unwind_tables(&data[..]).unwrap().frames.unwrap();
            let (mut at, mut fdes, mut zeros) = (start, 0, 0);
            while let Some(length) = u32_at(&data[..], at).filter(|&l| l != 0 && at < end) {
                if u32_at(&data[..], at + 4) != Some(0) {
                    fdes += 1;
                    zeros += usize::from(data[at + 8..at + 16] == [0; 8]);
                }
                at += 4 + length as usize;
            }
            assert!(fdes > 0 && zeros == fdes, "{zeros} of {fdes}");
            choice.apply(&mut data, 1, false);
            assert_eq!(data, plain);
        }
    }

    /// The unwind filter finds the tables and makes the FDEs of functions that only moved read
    /// the same: their code addresses 0, their lengths the gaps to the next function.
    #[test]
    fn unwind_tables_come_back_and_moved_functions_read_the_same() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..20 {
            let (plain, choice) = elf(&mut rng, false, true, false);
            assert!(has_unwind(&plain));
            let mut data = plain.clone();
            choice.apply(&mut data, 1, true);
            assert_ne!(data, plain);
            let u = unwind_tables(&data[..]).unwrap();
            let mut at = u.frames.0;
            let mut zeros = 0;
            while let Some(length) = u32_at(&data[..], at).filter(|&l| l != 0) {
                zeros += usize::from(u32_at(&data[..], at + 4) != Some(0) && u32_at(&data[..], at + 8) == Some(0));
                at += 4 + length as usize;
            }
            assert!(zeros >= u.entries - 1, "{zeros} of {}", u.entries);
            choice.apply(&mut data, 1, false);
            assert_eq!(data, plain);
        }
    }

    /// The addends filter finds the RELATIVE relocations' words that hold their addends, leaves
    /// zeros there, and comes back, alone and with the tables; a side without it is unchanged.
    #[test]
    fn addends_come_back_and_leave_zeros() {
        let mut rng = Rng(0x510e_527f_ade6_82d1);
        for case in 0..20 {
            let (plain, choice) = elf(&mut rng, false, case % 2 == 0, true);
            assert!(holds_addends(&plain));
            let mut data = plain.clone();
            addends(&mut data, true);
            let zeros = |d: &[u8]| d.as_chunks::<8>().0.iter().filter(|w| **w == [0; 8]).count();
            assert!(zeros(&data) > zeros(&plain) + 20, "case {case}");
            addends(&mut data, false);
            assert_eq!(data, plain);
            choice.apply(&mut data, 1, true);
            choice.apply(&mut data, 1, false);
            assert_eq!(data, plain);
            choice.apply(&mut data, 0, true);
            assert_eq!(addend_bits(&plain, &plain, true), ADDENDS * 3);
            choice.apply(&mut data, 0, false);
            assert_eq!(data, plain);
            let (filter, _) = split(&[u8::try_from(choice.filter).unwrap(), 9]).unwrap();
            assert_eq!(filter.filter, choice.filter);
        }
        assert!(split(&[ARM64 as u8 | ADDENDS as u8, 9]).is_err());
    }

    /// The ARM64 code bit: only on the ELF table filters, without Go's table, and it comes back
    /// exactly with the tables.
    /// An `AArch64` ELF of BL and ADRP words whose `count` program headers (of `entsize` bytes:
    /// 0, all one) name executable segments from each header's offset field on.
    #[cfg(feature = "std")]
    fn arm64_elf(words: usize, count: usize, entsize: usize, starts: &[u64]) -> Vec<u8> {
        let mut d = vec![0u8; 0x40];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        d[0x12] = 183;
        d[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
        d[0x36] = entsize as u8;
        d[0x38..0x3a].copy_from_slice(&(count as u16).to_le_bytes());
        for k in 0..count.max(1) {
            let mut h = [0u8; 56];
            h[..8].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
            h[8..16].copy_from_slice(&starts[k % starts.len()].to_le_bytes());
            h[32..40].copy_from_slice(&(1u64 << 40).to_le_bytes());
            if entsize > 0 || k == 0 {
                d.extend_from_slice(&h);
            }
        }
        for k in 0..words {
            d.extend_from_slice(&(if k % 2 == 0 { 0x9400_0000u32 | k as u32 } else { 0x9000_0000 | (k as u32) << 5 }).to_le_bytes());
        }
        d
    }

    /// The ARM64 filter rewrites each word once, by how many of the code ranges hold it, as
    /// many passes over each range would (65,535 program headers naming one segment walked the
    /// data once each, a pass a header; C24 sweep): the same bytes, in time linear in the data.
    #[cfg(feature = "std")]
    #[test]
    fn arm64_words_held_by_many_ranges_are_rewritten_once() {
        // Many passes, one a range (as before).
        let passes = |d: &mut Vec<u8>, forward: bool| {
            for (start, end) in code_ranges(d) {
                for pc in (start.next_multiple_of(4)..end.saturating_sub(3)).step_by(4) {
                    let v = u32_at(&d[..], pc).unwrap();
                    let w = if v >> 26 == 0x25 {
                        let imm = if forward { v.wrapping_add((pc >> 2) as u32) } else { v.wrapping_sub((pc >> 2) as u32) };
                        (v & 0xfc00_0000) | (imm & 0x03ff_ffff)
                    } else if v & 0x9f00_0000 == 0x9000_0000 {
                        let imm = ((v >> 29) & 3) | (((v >> 5) & 0x7ffff) << 2);
                        let page = (pc >> PAGE_BITS) as u32;
                        let imm = if forward { imm.wrapping_add(page) } else { imm.wrapping_sub(page) };
                        (v & 0x9f00_001f) | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5)
                    } else {
                        continue;
                    };
                    d[pc..pc + 4].copy_from_slice(&w.to_le_bytes());
                }
            }
        };
        for (count, entsize, starts) in [(1, 56, &[0u64][..]), (3, 0, &[0]), (5, 56, &[0x203, 0x40, 0x1001, 0x2000, 0x40])] {
            let plain = arm64_elf(4096, count, entsize, starts);
            for forward in [true, false] {
                let (mut once, mut many) = (plain.clone(), plain.clone());
                arm64(&mut once, forward);
                passes(&mut many, forward);
                assert!(once == many, "{count} headers of {entsize} bytes, forward {forward}");
            }
            let mut back = plain.clone();
            arm64(&mut back, true);
            arm64(&mut back, false);
            assert_eq!(back, plain);
        }
        let time = |count: usize| {
            let mut d = arm64_elf(1 << 14, count, 0, &[0]);
            let start = std::time::Instant::now();
            arm64(&mut d, true);
            start.elapsed()
        };
        let (one, many) = ((0..3).map(|_| time(1)).min().unwrap(), (0..3).map(|_| time(65_535)).min().unwrap());
        // 65,535 passes took 10^9 steps (seconds); one, and sorting where they start and end, ms.
        assert!(many.as_nanos() <= 8 * one.as_nanos() + 50_000_000, "{one:?} for one header, {many:?} for 65,535");
    }

    #[test]
    fn arm64_code_with_tables() {
        for (filter, ok) in [
            (ELF_TABLES | ARM64_CODE, true),
            (ELF_RELA | ARM64_CODE | ADDENDS << 1, true),
            (MACHO_TABLES | ARM64_CODE, false),
            (ELF_TABLES | ARM64_CODE | GO_FUNCS, false),
            (ARM64 | ARM64_CODE, false),
            (PE_TABLES | ARM64_CODE, false),
        ] {
            let mut delta = Vec::new();
            crate::write_varint(&mut delta, filter);
            delta.extend_from_slice(&[0, 0, 9]);
            assert_eq!(split(&delta).is_ok(), ok, "{filter}");
        }
        let mut rng = Rng(0x1f83_d9ab_fb41_bd6b);
        for case in 0..10 {
            let (mut plain, mut choice) = elf(&mut rng, false, case % 2 == 0, false);
            // An AArch64 image whose one executable segment covers the tables.
            plain[0x12] = 183;
            let phoff = plain.len();
            plain.extend_from_slice(&[0u8; 56]);
            plain[phoff..phoff + 8].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
            let end = plain.len() as u64;
            plain[phoff + 32..phoff + 40].copy_from_slice(&end.to_le_bytes());
            plain[0x20..0x28].copy_from_slice(&(phoff as u64).to_le_bytes());
            plain[0x36] = 56;
            plain[0x38] = 1;
            choice.filter |= ARM64_CODE;
            assert!(!never_lost(choice.filter));
            #[cfg(feature = "std")]
            assert!(Undo::plan(choice, &plain[..]).is_none());
            let mut data = plain.clone();
            choice.apply(&mut data, 1, true);
            assert_ne!(data, plain);
            choice.apply(&mut data, 1, false);
            assert_eq!(data, plain);
        }
    }

    /// `data` with `choice` undone as [`Undo`] undoes it while it is decoded, in pieces of
    /// random sizes, or whole where it cannot.
    #[cfg(feature = "std")]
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
            let done = undo.advance(&mut held, held_at, data.len(), crate::Lim::none(usize::MAX)).unwrap().min(held_at + held.len()) - held_at;
            out.extend_from_slice(&held[..done]);
            held.drain(..done);
            held_at += done;
        }
        assert_eq!(held.len(), 0);
        out
    }

    /// Undone while decoded, filtered images come back as undone whole: as made, and with
    /// bytes of their headers and tables damaged (any delta must decode one way).
    #[cfg(feature = "std")]
    #[test]
    fn undo_in_order_matches_the_whole_undoing() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut planned = 0;
        for case in 0..400 {
            let (plain, choice) = match case % 3 {
                0 => elf(&mut rng, case % 4 == 0, case % 6 < 3, case % 5 < 3),
                1 => pe(&mut rng, case % 4 == 1, case % 6 < 3),
                _ => {
                    let n = 64 + rng.below(300);
                    macho(&mut rng, case % 4 == 2, n)
                }
            };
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

    /// A Mach-O image whose `__unwind_info` holds `pages` compressed pages of `per` functions
    /// (each an FDE's encoding) and `unused` bytes after them, and a `__eh_frame` of 64 zero
    /// bytes.
    fn unwind_info_image(pages: usize, per: usize, unused: usize) -> Vec<u8> {
        let index = 32;
        let first = index + 12 * (pages + 1);
        let page = 12 + 4 * per;
        let info_len = first + pages * page + unused;
        let (info_at, commands) = (4096usize, 72 + 2 * 80u32);
        let mut d = alloc::vec![0u8; info_at + info_len + 64];
        let put32 = |d: &mut [u8], at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        d[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        put32(&mut d, 4, 0x0100_0007);
        put32(&mut d, 16, 1);
        put32(&mut d, 20, commands);
        put32(&mut d, 32, 0x19);
        put32(&mut d, 36, commands);
        d[40..46].copy_from_slice(b"__TEXT");
        d[56..64].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        put32(&mut d, 96, 2);
        for (k, (name, at, len)) in [(&b"__unwind_info"[..], info_at, info_len), (b"__eh_frame", info_at + info_len, 64)].into_iter().enumerate() {
            let s = 104 + 80 * k;
            d[s..s + name.len()].copy_from_slice(name);
            d[s + 16..s + 22].copy_from_slice(b"__TEXT");
            d[s + 32..s + 40].copy_from_slice(&(0x1_0000_0000u64 + at as u64).to_le_bytes());
            d[s + 40..s + 48].copy_from_slice(&(len as u64).to_le_bytes());
            put32(&mut d, s + 48, at as u32);
        }
        for (k, v) in [1u32, 28, 1, 0, 0, index as u32, (pages + 1) as u32].into_iter().enumerate() {
            put32(&mut d, info_at + 4 * k, v);
        }
        put32(&mut d, info_at + 28, dwarf_mode(false));
        for p in 0..pages {
            let at = first + p * page;
            put32(&mut d, info_at + index + 12 * p, (p * per * 16) as u32);
            put32(&mut d, info_at + index + 12 * p + 4, at as u32);
            put32(&mut d, info_at + at, 3);
            d[info_at + at + 4..info_at + at + 8].copy_from_slice(&[12, 0, per as u8, (per >> 8) as u8]);
            for f in 0..per {
                put32(&mut d, info_at + at + 12 + 4 * f, (f * 16) as u32);
            }
        }
        put32(&mut d, info_at + index + 12 * pages, (pages * per * 16) as u32);
        d
    }

    /// The images of the 32-bit tests below, small: chosen, filtered and back.
    #[test]
    fn unwind_images_of_the_32_bit_tests_come_back() {
        for (mut d, filter) in [(unwind_info_image(1, 100, 4096), MACHO_TABLES), (elf_with_cies(1000), ELF_TABLES)] {
            let plain = d.clone();
            let filter = Choice { filter, go: [0; 2] };
            assert_eq!(filter.apply_limited(&mut d, 1, true, crate::Lim::none(usize::MAX)), Ok(()));
            assert_eq!(filter.apply_limited(&mut d, 1, false, crate::Lim::none(usize::MAX)), Ok(()));
            assert_eq!(d, plain);
        }
        assert!(has_macho_unwind(&unwind_info_image(1, 100, 4096)) && has_unwind(&elf_with_cies(1000)));
    }

    /// A Mach-O whose `__unwind_info` is 200 MiB, its tables one page of 100 functions and the
    /// rest unused: its filter is chosen, applied and undone on 32-bit targets as before council
    /// round 14's sweep, only tables that cannot be held being too large (that fix took the
    /// section's length; council round 15, Sol L3). Address space for the image and a copy.
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "400 MB of address space: run alone"]
    #[allow(clippy::manual_assert_eq)] // 200 MiB each: no listing of them
    fn unwind_info_with_small_tables_in_a_large_section_is_filtered() {
        let mut d = unwind_info_image(1, 100, 200 << 20);
        let plain = d.clone();
        let filter = Choice { filter: MACHO_TABLES, go: [0; 2] };
        assert_eq!(filter.apply_limited(&mut d, 1, true, crate::Lim::none(usize::MAX)), Ok(()));
        assert!(d != plain);
        assert_eq!(filter.apply_limited(&mut d, 1, false, crate::Lim::none(usize::MAX)), Ok(()));
        assert!(d == plain);
        assert!(has_macho_unwind(&d));
    }

    /// A little-endian ELF64 file of an `.eh_frame_hdr` of 64 entries and an `.eh_frame` of
    /// `cies` CIEs of 8 bytes.
    fn elf_with_cies(cies: usize) -> Vec<u8> {
        let (hdr, frames) = (0x40usize, 0x400usize);
        let names = frames + 8 * cies;
        let shoff = (names + 35).next_multiple_of(8);
        let mut d = alloc::vec![0u8; shoff + 4 * 0x40];
        put(&mut d, 0, b"\x7fELF\x02\x01");
        put(&mut d, 0x28, &(shoff as u64).to_le_bytes());
        put(&mut d, 0x3a, &0x40u16.to_le_bytes());
        put(&mut d, 0x3c, &4u16.to_le_bytes());
        put(&mut d, 0x3e, &3u16.to_le_bytes());
        put(&mut d, hdr, &[1, 0x1b, 0x03, 0x3b]);
        put(&mut d, hdr + 8, &64u32.to_le_bytes());
        for at in (frames..names).step_by(8) {
            d[at] = 4;
        }
        put(&mut d, names, b"\0.eh_frame_hdr\0.eh_frame\0.shstrtab\0");
        for (k, (name, start, end, kind)) in [(1u32, hdr, hdr + 12 + 8 * 64, 1u32), (15, frames, names, 1), (25, names, names + 35, 3)].into_iter().enumerate() {
            let s = shoff + 0x40 * (k + 1);
            put(&mut d, s, &name.to_le_bytes());
            put(&mut d, s + 4, &kind.to_le_bytes());
            put(&mut d, s + 0x10, &(0x40_0000 + start as u64).to_le_bytes());
            put(&mut d, s + 0x18, &(start as u64).to_le_bytes());
            put(&mut d, s + 0x20, &((end - start) as u64).to_le_bytes());
        }
        d
    }

    /// An ELF whose `.eh_frame` holds 2^27 + 1 CIEs of 8 bytes (1 GiB): its CIE list (8 bytes a
    /// CIE on 32-bit targets, doubled: 2 GiB) cannot be held, so its filter is too large to apply
    /// or undo and is not chosen (it panicked with "capacity overflow"; council round 15, Opus
    /// L2). 1 GiB written, 2 GiB before the fix: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1 GiB written, 2 GiB before the fix: run alone"]
    fn eh_frames_past_what_a_vec_holds_are_too_large() {
        let mut d = elf_with_cies((1 << 27) + 1);
        let filter = Choice { filter: ELF_TABLES, go: [0; 2] };
        for forward in [true, false] {
            assert_eq!(filter.apply_limited(&mut d, 1, forward, crate::Lim::none(usize::MAX)), Err(Error::TooLarge));
        }
        assert!(!has_unwind(&d));
    }

    /// The Mach-O tables' 32-bit bound follows the target's layout of their entries: 48 bytes a
    /// function where `u64` is 4-byte aligned (i686), 64 where it is 8-byte aligned (wasm32,
    /// arm32 and 64-bit targets): 48 on every 32-bit target let wasm32 and arm32 abort (council
    /// round 16, Neon M1). The build checks the other tables against it (a `const` assertion).
    #[test]
    fn macho_bounds_follow_the_layout() {
        assert_eq!(FUNCTION_BYTES, if align_of::<u64>() == 4 { 48 } else { 64 });
        assert_eq!(TABLES_HELD, isize::MAX.unsigned_abs() / (FUNCTION_BYTES / 4));
        assert_eq!(Choice { filter: MACHO_TABLES, go: [0; 2] }.holds(&mut [], 0, true), Ok(()));
    }

    /// A growth refused while `decode_stream_mut` filters the caller's base in place leaves the
    /// base as it was: it is filtered where its tables hold, or the process aborts as where memory
    /// is not given, never refused part filtered (it was, through `apply_limited`; council round
    /// 16, Opus L1). Each growth of the decode failed in turn.
    #[cfg(feature = "std")]
    #[test]
    fn refused_growths_leave_an_in_place_base_as_it_was() {
        use crate::grow::faults;
        let mut rng = Rng(12);
        let (mut base, choice) = macho(&mut rng, false, 70);
        let (mut new, _) = macho(&mut rng, false, 80);
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..(6usize << 20)).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x.to_le_bytes()[0] }).collect();
        base.extend_from_slice(&noise);
        new.extend_from_slice(&noise[..3 << 20]);
        new.extend_from_slice(&noise[(3 << 20) + 5000..]);
        let mut delta = vec![FILTER_BYTE];
        write(choice, &mut delta);
        let inner = crate::encode_one(&choice.filtered(&base, 0).unwrap(), &choice.filtered(&new, 1).unwrap(), crate::Options::level(1).threads(2));
        assert_eq!((crate::read_varint(&inner).unwrap().0 >> 2) & 3, crate::LAYOUT_SEGMENTED);
        delta.extend(inner);
        let one = crate::DecodeOptions::default().threads(1);
        faults::fail(usize::MAX);
        let mut back = Vec::new();
        crate::decode_stream_mut(&mut base.clone(), &delta[..], &mut back, one).unwrap();
        assert_eq!(back, new);
        let (seen, _) = faults::seen();
        assert!(seen > 0);
        for k in 0..seen {
            let (mut back, mut changing) = (Vec::new(), base.clone());
            faults::fail(k);
            let r = crate::decode_stream_mut(&mut changing, &delta[..], &mut back, one);
            faults::fail(usize::MAX);
            assert!(changing == base, "growth {k} of {seen}: the base left changed ({r:?})");
            assert!(r.is_err() || back == new, "growth {k} of {seen}");
        }
    }

    /// Overlapping ARM64 executable segments whose inner end is not `3 mod 4` (including normal
    /// 4-byte-aligned ends) and short segments empty after 4-byte alignment must match the
    /// per-range reference pass, never underflow `held`, and round-trip losslessly through both
    /// `arm64` and full delta encode/decode (council round 18, H1 + L1).
    #[cfg(feature = "std")]
    #[test]
    fn arm64_overlapping_and_short_segments_roundtrip() {
        let elf_with_segments = |segs: &[(u64, u64)], payload: &[u8]| {
            let phoff = 0x40usize;
            let entsize = 56usize;
            let mut d = vec![0u8; phoff + segs.len() * entsize];
            d[..6].copy_from_slice(b"\x7fELF\x02\x01");
            d[0x12] = 183;
            d[0x20..0x28].copy_from_slice(&(phoff as u64).to_le_bytes());
            d[0x36..0x38].copy_from_slice(&(entsize as u16).to_le_bytes());
            d[0x38..0x3a].copy_from_slice(&(segs.len() as u16).to_le_bytes());
            for (k, &(off, len)) in segs.iter().enumerate() {
                let h = &mut d[phoff + k * entsize..phoff + (k + 1) * entsize];
                h[..8].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
                h[8..16].copy_from_slice(&off.to_le_bytes());
                h[32..40].copy_from_slice(&len.to_le_bytes());
            }
            d.extend_from_slice(payload);
            d
        };
        let passes = |d: &mut Vec<u8>, forward: bool| {
            for (start, end) in code_ranges(d) {
                for pc in (start.next_multiple_of(4)..end.saturating_sub(3)).step_by(4) {
                    let v = u32_at(&d[..], pc).unwrap();
                    let w = if v >> 26 == 0x25 {
                        let imm = if forward { v.wrapping_add((pc >> 2) as u32) } else { v.wrapping_sub((pc >> 2) as u32) };
                        (v & 0xfc00_0000) | (imm & 0x03ff_ffff)
                    } else if v & 0x9f00_0000 == 0x9000_0000 {
                        let imm = ((v >> 29) & 3) | (((v >> 5) & 0x7ffff) << 2);
                        let page = (pc >> PAGE_BITS) as u32;
                        let imm = if forward { imm.wrapping_add(page) } else { imm.wrapping_sub(page) };
                        (v & 0x9f00_001f) | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5)
                    } else {
                        continue;
                    };
                    d[pc..pc + 4].copy_from_slice(&w.to_le_bytes());
                }
            }
        };
        // Payload containing BL, ADRP, and opcode-adjacent bytes where misaligned reads clobber opcodes.
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x94, 0x00, 0x00, 0x94, 0x00, 0x94, 0x00, 0x90]);
        for k in 0u32..128 {
            let word = match k % 3 {
                0 => 0x9400_0000 | (k * 7),
                1 => 0x9000_0000 | ((k * 13) << 5),
                _ => 0x9494_9090 ^ k.wrapping_mul(0x0101_0101),
            };
            payload.extend_from_slice(&word.to_le_bytes());
        }
        // Cover overlapping ends at every residue mod 4, short empty-after-alignment segments,
        // and disjoint segments with a held == 0 gap between them.
        let base_off = (0x40 + 4 * 56) as u64;
        let cases: &[&[(u64, u64)]] = &[
            &[(base_off, 128), (base_off, 24)],
            &[(base_off, 128), (base_off, 25)],
            &[(base_off, 128), (base_off, 26)],
            &[(base_off, 128), (base_off, 27)],
            &[(base_off + 1, 2), (base_off, 64)],
            &[(base_off + 1, 3), (base_off + 2, 1), (base_off + 3, 2)],
            &[(base_off, 32), (base_off + 64, 32), (base_off + 4, 20), (base_off + 12, 80)],
        ];
        for (idx, segs) in cases.iter().enumerate() {
            let plain = elf_with_segments(segs, &payload);
            for forward in [true, false] {
                let (mut once, mut many) = (plain.clone(), plain.clone());
                arm64(&mut once, forward);
                passes(&mut many, forward);
                assert_eq!(once, many, "case {idx} forward={forward}");
            }
            let mut back = plain.clone();
            arm64(&mut back, true);
            arm64(&mut back, false);
            assert_eq!(back, plain, "case {idx} round-trip");
        }
        // End-to-end filtered delta round-trip (level 4 uses ARM64 filter) with overlapping
        // page-aligned segments.
        let mut big = Vec::new();
        for k in 0u32..1500 {
            let word = if k % 2 == 0 { 0x9400_0000 | (k + 1) } else { 0x9000_0000 | ((k + 1) << 5) };
            big.extend_from_slice(&word.to_le_bytes());
        }
        let segs = &[(0x100, 0x1400), (0x100, 0x400)];
        let base = elf_with_segments(segs, &big);
        let mut new_payload = big;
        new_payload.splice(0..0, [0x1f, 0x20, 0x03, 0xd5].repeat(8));
        let new = elf_with_segments(segs, &new_payload);
        let delta = crate::encode_with(&base, &new, crate::Options::level(4).threads(1));
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        let (mut base_mut, mut got) = (base.clone(), Vec::new());
        crate::decode_mapped_mut(&mut base_mut, &delta, &mut got, crate::DecodeOptions::default()).unwrap();
        assert_eq!(got, new);
        assert_eq!(base_mut, base);
    }

    /// `decode_one_mut` releases PE unwind's forward-only scratch (`24 * pdata`) right after
    /// rewriting `base`, keeping only undo's (`9 * pdata`) while decoding the inner delta
    /// (council round 18, Opus L1).
    #[cfg(feature = "std")]
    #[test]
    fn pe_unwind_in_place_releases_forward_scratch_before_inner() {
        let mut rng = Rng(0x510e_527f_9b05_688c);
        let (base, choice) = pe(&mut rng, false, true);
        assert_eq!(table_filter(choice.filter), PE_UNWIND);
        let pdata = pdata_range(&base[..]).map(|(s, e)| e - s).unwrap();
        let forward = pdata * PE_UNWIND_SCRATCH;
        let undo = pdata * PE_UNDO_SCRATCH;
        assert!(forward > undo);
        let mut new = base.clone();
        // Grow `new` so `room(new)` + `undo` fits below `forward` + `room(new)`.
        let pad = forward - undo;
        new.extend(core::iter::repeat_n(0x42u8, pad));
        let delta = crate::encode_with(&base, &new, crate::Options::level(crate::DEFAULT_LEVEL).threads(1));
        assert_eq!(delta[0], FILTER_BYTE);
        assert_eq!(table_filter(split(&delta[1..]).unwrap().0.filter), PE_UNWIND);
        let out_room = crate::sync::room(new.len());
        // Budget fits `max(forward, undo + out_room + small slack)` but NOT `forward + out_room`.
        let tight = forward.max(undo + out_room) + 8192;
        assert!(tight < forward + out_room);
        let (mut base_mut, mut got) = (base.clone(), Vec::new());
        crate::decode_mapped_mut(&mut base_mut, &delta, &mut got, crate::DecodeOptions::default().threads(1).max_memory(Some(tight))).unwrap();
        assert_eq!(got, new);
        assert_eq!(base_mut, base);
    }

    /// ARM64 Mach-O and ELF segment parsers protect every inspected header/command field even when
    /// `sizeofcmds` or `phentsize` is smaller than the fields read, so `arm64` is always an exact
    /// involution and in-place APIs always restore caller buffers (council r19, Astra A1).
    #[test]
    fn arm64_headers_protected_beyond_declared_table_size() {
        // 104-byte ARM64 Mach-O with sizeofcmds = 0, ncmds = 1, LC_SEGMENT_64 at offset 32 whose
        // initprot (offset 92..96) has VM_PROT_EXECUTE (bit 2) and is also an ARM64 BL opcode.
        let mut macho = vec![0u8; 104];
        macho[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        macho[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        macho[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        macho[20..24].copy_from_slice(&0u32.to_le_bytes()); // sizeofcmds = 0
        macho[32..36].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        macho[36..40].copy_from_slice(&72u32.to_le_bytes()); // cmdsize = 72
        macho[72..80].copy_from_slice(&0u64.to_le_bytes()); // fileoff = 0
        macho[80..88].copy_from_slice(&104u64.to_le_bytes()); // filesize = 104
        macho[92..96].copy_from_slice(&0x9400_0005u32.to_le_bytes()); // initprot (BL + VM_PROT_EXECUTE)
        macho[96..100].copy_from_slice(&0x9400_0010u32.to_le_bytes()); // real code word after inspected header
        let ranges = code_ranges(&macho);
        assert!(ranges.iter().all(|&(s, _)| s >= 96), "inspected Mach-O bytes must be protected: {ranges:?}");
        let mut round = macho.clone();
        arm64(&mut round, true);
        assert_eq!(&round[..96], &macho[..96]);
        arm64(&mut round, false);
        assert_eq!(round, macho);
        // In-place decode error path (`decode_stream_mut` / `decode_mapped_mut`) must restore base.
        #[cfg(feature = "std")]
        {
            let mut base_mut = macho.clone();
            let mut out = Vec::new();
            let err = crate::decode_stream_mut(&mut base_mut, &[0x20u8, 0x01, 0x01][..], &mut out, crate::DecodeOptions::default());
            assert!(err.is_err());
            assert_eq!(base_mut, macho, "decode_stream_mut must restore base on error");
            let mut new_mut = macho.clone();
            let delta = crate::encode_with_mut(&mut base_mut, &mut new_mut, crate::Options::level(4).threads(1));
            assert_eq!(base_mut, macho, "encode_with_mut must restore base");
            assert_eq!(new_mut, macho, "encode_with_mut must restore new");
            assert_eq!(crate::decode(&macho, &delta).unwrap(), macho);
        }
        // AArch64 ELF64 with undersized phentsize = 12 (< 40): inspected bytes up to phoff + 40
        // (0x68) must be protected even if the segment starts at 0.
        let mut elf = vec![0u8; 128];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x12] = 183; // EM_AARCH64
        elf[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes()); // e_phoff = 0x40
        elf[0x36..0x38].copy_from_slice(&12u16.to_le_bytes()); // e_phentsize = 12 (< 40)
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1
        elf[0x40..0x44].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[0x44..0x48].copy_from_slice(&0x9400_0005u32.to_le_bytes()); // PF_X | BL
        elf[0x48..0x50].copy_from_slice(&0u64.to_le_bytes()); // p_offset = 0
        elf[0x60..0x68].copy_from_slice(&128u64.to_le_bytes()); // p_filesz = 128
        elf[0x54..0x58].copy_from_slice(&0x9400_0020u32.to_le_bytes()); // BL inside inspected phdr
        elf[0x68..0x6c].copy_from_slice(&0x9400_0030u32.to_le_bytes()); // code after 0x68
        let eranges = code_ranges(&elf);
        assert!(eranges.iter().all(|&(s, _)| s >= 0x68), "inspected ELF phdr bytes must be protected: {eranges:?}");
        let mut eround = elf.clone();
        arm64(&mut eround, true);
        assert_eq!(&eround[..0x68], &elf[..0x68]);
        arm64(&mut eround, false);
        assert_eq!(eround, elf);
    }

    /// Last-command `cmdsize = 0xffffffff` must not discard prior ranges on 32-bit targets,
    /// `x86_target_end` must not fall back to `data.len()` when `end - code > u32::MAX`, and
    /// ELF64 `Relocated` must handle 64-bit section addresses and flags identically across
    /// pointer widths (council r20, Astra F1).
    #[test]
    fn macho_last_command_overflow_matches_across_widths() {
        // Exact 108-byte Filter 1 splice from council r20 Astra F1:
        // `20 01` (Filter 1) + `05 17` (insert 104 bytes) + 104-byte Mach-O ARM64 payload.
        let mut payload = vec![0u8; 104];
        payload[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        payload[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        payload[16..20].copy_from_slice(&1u32.to_le_bytes());
        payload[20..24].copy_from_slice(&0u32.to_le_bytes());
        payload[32..36].copy_from_slice(&0x19u32.to_le_bytes());
        payload[36..40].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        payload[72..80].copy_from_slice(&96u64.to_le_bytes());
        payload[80..88].copy_from_slice(&4u64.to_le_bytes());
        payload[92..96].copy_from_slice(&4u32.to_le_bytes());
        payload[96..100].copy_from_slice(&0x9400_0018u32.to_le_bytes());
        let mut delta = vec![0x20, 0x01, 0x05, 0x17];
        delta.extend_from_slice(&payload);
        let decoded = crate::decode(&[] as &[u8], &delta).expect("Filter 1 splice must decode");
        assert_eq!(decoded.len(), 104);
        assert_eq!(u32::from_le_bytes(decoded[96..100].try_into().unwrap()), 0x9400_0000);

        // x86-64 Mach-O with one LC_SEGMENT_64 whose cmdsize = 0xffffffff and one instruction section.
        let mut x86 = vec![0u8; 256];
        x86[0..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01]);
        x86[16..20].copy_from_slice(&1u32.to_le_bytes());
        x86[32..36].copy_from_slice(&0x19u32.to_le_bytes());
        x86[36..40].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        x86[32 + 64..32 + 68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
        let sec = 32 + 72;
        x86[sec + 40..sec + 48].copy_from_slice(&32u64.to_le_bytes()); // size = 32
        x86[sec + 48..sec + 52].copy_from_slice(&200u32.to_le_bytes()); // offset = 200
        x86[sec + 64..sec + 68].copy_from_slice(&0x8000_0000u32.to_le_bytes()); // S_ATTR_PURE_INSTRUCTIONS
        assert_eq!(x86_code_ranges(&x86), vec![(200, 232)]);

        // x86-64 ELF64 where address span `end - code > u32::MAX` must clamp to `cap`, not `data.len()`.
        let mut elf = vec![0u8; 128];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18..20].copy_from_slice(&62u16.to_le_bytes());
        elf[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[68..72].copy_from_slice(&1u32.to_le_bytes()); // PF_X
        elf[64 + 8..64 + 16].copy_from_slice(&0u64.to_le_bytes()); // p_offset
        elf[64 + 16..64 + 24].copy_from_slice(&0x1000u64.to_le_bytes()); // p_vaddr
        elf[64 + 40..64 + 48].copy_from_slice(&0x2_0000_0000u64.to_le_bytes()); // p_memsz > u32::MAX
        assert_eq!(x86_target_end(&elf), elf.len() * 2 + (1 << 26));

        // ELF64 Relocated: high-64-bit virtual address (>= 4 GiB) is matched and non-writable
        // high-bit sh_flags (0x1_0000_0000) is NOT treated as writable on 32-bit targets.
        let mut rel_elf = vec![0u8; 512];
        rel_elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        rel_elf[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
        rel_elf[0x28..0x30].copy_from_slice(&256u64.to_le_bytes()); // e_shoff = 256
        rel_elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize = 64
        rel_elf[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes()); // e_shnum = 3
        // Section 0: SHT_RELA (4) at offset 64, size 24, entsize 24.
        let s0 = 256;
        rel_elf[s0 + 4..s0 + 8].copy_from_slice(&4u32.to_le_bytes());
        rel_elf[s0 + 0x18..s0 + 0x20].copy_from_slice(&64u64.to_le_bytes());
        rel_elf[s0 + 0x20..s0 + 0x28].copy_from_slice(&24u64.to_le_bytes());
        rel_elf[s0 + 0x38..s0 + 0x40].copy_from_slice(&24u64.to_le_bytes());
        // Section 1: non-writable PROGBITS with sh_flags = 1 << 32 (bit 0 clear).
        let s1 = 256 + 64;
        rel_elf[s1 + 4..s1 + 8].copy_from_slice(&1u32.to_le_bytes());
        rel_elf[s1 + 8..s1 + 16].copy_from_slice(&(1u64 << 32).to_le_bytes());
        rel_elf[s1 + 0x10..s1 + 0x18].copy_from_slice(&0x1000u64.to_le_bytes());
        rel_elf[s1 + 0x18..s1 + 0x20].copy_from_slice(&128u64.to_le_bytes());
        rel_elf[s1 + 0x20..s1 + 0x28].copy_from_slice(&16u64.to_le_bytes());
        // Section 2: writable PROGBITS at virtual address 0x2_0000_0000 (> u32::MAX), file offset 160.
        let s2 = 256 + 128;
        rel_elf[s2 + 4..s2 + 8].copy_from_slice(&1u32.to_le_bytes());
        rel_elf[s2 + 8..s2 + 16].copy_from_slice(&1u64.to_le_bytes());
        rel_elf[s2 + 0x10..s2 + 0x18].copy_from_slice(&0x2_0000_0000u64.to_le_bytes());
        rel_elf[s2 + 0x18..s2 + 0x20].copy_from_slice(&160u64.to_le_bytes());
        rel_elf[s2 + 0x20..s2 + 0x28].copy_from_slice(&16u64.to_le_bytes());
        // RELA entry at 64: r_offset = 0x2_0000_0000, r_info = 8 (R_X86_64_RELATIVE), r_addend = 0x1234.
        rel_elf[64..72].copy_from_slice(&0x2_0000_0000u64.to_le_bytes());
        rel_elf[72..80].copy_from_slice(&8u64.to_le_bytes());
        rel_elf[80..88].copy_from_slice(&0x1234u64.to_le_bytes());
        let mut r = Relocated::of(&rel_elf[..]).expect("Relocated must parse");
        assert_eq!(r.sections, vec![(0x2_0000_0000, 160, 16)]);
        assert_eq!(r.word(&rel_elf[64..88]), Some(160));
    }

    /// A PE optional header too small to hold the directory count and requested directory entry
    /// must be rejected so Filter 7 and Filter 13 never overwrite the metadata needed to restore
    /// the input or mutate caller-owned slices (council r21, Astra F1).
    #[test]
    fn pe_undersized_optional_header_protects_metadata_and_inputs() {
        // Exact 256-byte F1 fixture from council r21 Astra F1 (`optional = 2`, section `90..130`,
        // directory 3 at `220..232` pointing at itself).
        let mut f1 = vec![0u8; 256];
        f1[0..2].copy_from_slice(b"MZ");
        f1[60..64].copy_from_slice(&64u32.to_le_bytes());
        f1[64..68].copy_from_slice(b"PE\0\0");
        f1[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
        f1[70..72].copy_from_slice(&1u16.to_le_bytes());
        f1[84..86].copy_from_slice(&2u16.to_le_bytes());
        f1[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
        f1[102..106].copy_from_slice(&4096u32.to_le_bytes());
        f1[106..110].copy_from_slice(&12u32.to_le_bytes());
        f1[110..114].copy_from_slice(&220u32.to_le_bytes());
        f1[196..200].copy_from_slice(&4u32.to_le_bytes());
        f1[220..224].copy_from_slice(&1u32.to_le_bytes());
        f1[224..228].copy_from_slice(&4096u32.to_le_bytes());
        f1[228..232].copy_from_slice(&12u32.to_le_bytes());

        assert_eq!(pe_directory(&f1[..], 3), None);
        assert_eq!(pdata_range(&f1[..]), None);
        assert!(pe_layout(&f1[..]).is_none());

        // Directory 5 requires optional header >= 160; populate bytes 240..248 (dir 5 at
        // header + 152) with a mappable RVA and size so the check itself — not a zero RVA —
        // rejects optional < 160 and accepts optional == 160.
        let make_dir5_case = |optional: u16| {
            let mut buf = vec![0u8; 320];
            buf[0..2].copy_from_slice(b"MZ");
            buf[60..64].copy_from_slice(&64u32.to_le_bytes());
            buf[64..68].copy_from_slice(b"PE\0\0");
            buf[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
            buf[70..72].copy_from_slice(&1u16.to_le_bytes());
            buf[84..86].copy_from_slice(&optional.to_le_bytes());
            buf[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
            buf[196..200].copy_from_slice(&6u32.to_le_bytes()); // 6 directories
            // Dir 3 at 88 + 136 = 224: RVA 4096, size 12.
            buf[224..228].copy_from_slice(&4096u32.to_le_bytes());
            buf[228..232].copy_from_slice(&12u32.to_le_bytes());
            // Dir 5 at 88 + 152 = 240: mappable RVA 4096, size 24 (overlaps section header Name
            // bytes when optional < 160).
            buf[240..244].copy_from_slice(&4096u32.to_le_bytes());
            buf[244..248].copy_from_slice(&24u32.to_le_bytes());
            let table = 88 + usize::from(optional);
            let table_end = table + 40;
            buf[table + 12..table + 16].copy_from_slice(&4096u32.to_le_bytes());
            buf[table + 16..table + 20].copy_from_slice(&24u32.to_le_bytes());
            buf[table + 20..table + 24].copy_from_slice(&u32::try_from(table_end).unwrap().to_le_bytes());
            (buf, table_end)
        };
        for optional in [152u16, 159u16] {
            let (buf, table_end) = make_dir5_case(optional);
            assert_eq!(pe_directory(&buf[..], 3), Some((table_end, table_end + 12)));
            assert_eq!(pe_directory(&buf[..], 5), None);
            let layout = pe_layout(&buf[..]).expect("dir 3 is valid");
            assert_eq!(layout.fixed, vec![(0, table_end), (table_end, table_end + 12)]);
        }
        let (buf160, table_end160) = make_dir5_case(160);
        assert_eq!(pe_directory(&buf160[..], 3), Some((table_end160, table_end160 + 12)));
        assert_eq!(pe_directory(&buf160[..], 5), Some((table_end160, table_end160 + 24)));
        let layout160 = pe_layout(&buf160[..]).expect("dir 3 and dir 5 both valid at optional = 160");
        assert_eq!(
            layout160.fixed,
            vec![(0, table_end160), (table_end160, table_end160 + 12), (table_end160, table_end160 + 24)]
        );

        // Ordinary level-1 round trip with byte 255 changed to 1: both `encode_with` and
        // `encode_with_mut` must round-trip byte-for-byte and leave caller buffers unchanged.
        let mut new = f1.clone();
        new[255] = 1;
        let opts = crate::Options::level(1);
        let delta = crate::encode_with(&f1, &new, opts);
        assert_eq!(crate::decode(&f1, &delta).unwrap(), new);

        let (mut base_mut, mut new_mut) = (f1.clone(), new.clone());
        let delta_mut = crate::encode_with_mut(&mut base_mut, &mut new_mut, opts);
        assert_eq!(base_mut, f1, "encode_with_mut must leave caller base unchanged");
        assert_eq!(new_mut, new, "encode_with_mut must leave caller new unchanged");
        assert_eq!(crate::decode(&f1, &delta_mut).unwrap(), new);

        // `decode` (no_std) and `decode_stream_mut` (std) with `20 07 15` (0-byte end splice)
        // and truncated `20 07 05`: output matches and caller base stays byte-for-byte unchanged.
        assert_eq!(crate::decode(&f1, &[0x20, 0x07, 0x15]).unwrap(), f1);
        assert!(crate::decode(&f1, &[0x20, 0x07, 0x05]).is_err());

        #[cfg(feature = "std")]
        {
            let mut base_mut = f1.clone();
            let mut out = Vec::new();
            crate::decode_stream_mut(&mut base_mut, &[0x20, 0x07, 0x15][..], &mut out, crate::DecodeOptions::default()).unwrap();
            assert_eq!(out, f1);
            assert_eq!(base_mut, f1, "decode_stream_mut must restore caller base on 20 07 15");

            let mut base_mut = f1.clone();
            let err = crate::decode_stream_mut(&mut base_mut, &[0x20, 0x07, 0x05][..], Vec::new(), crate::DecodeOptions::default());
            assert!(err.is_err(), "truncated 20 07 05 splice must fail");
            assert_eq!(base_mut, f1, "decode_stream_mut must leave caller base unchanged on truncated 20 07 05");
        }
    }

    /// PE directory upper endpoints (`start + size` and `raw + raw_size`) must clip identically
    /// across 32-bit and 64-bit targets when either sum overflows `u32::MAX` (council r21, Astra
    /// F2).
    #[test]
    fn pe_directory_upper_endpoint_overflow_matches_across_widths() {
        // Exact 384-byte F2 fixture from council r21 Astra F2 (`size = 0xffffffff`).
        let make_f2 = |dir_size: u32, raw_size: u32, dir_k: usize| {
            let mut buf = vec![0u8; 384];
            buf[0..2].copy_from_slice(b"MZ");
            buf[60..64].copy_from_slice(&64u32.to_le_bytes());
            buf[64..68].copy_from_slice(b"PE\0\0");
            buf[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
            buf[70..72].copy_from_slice(&1u16.to_le_bytes());
            buf[84..86].copy_from_slice(&240u16.to_le_bytes());
            buf[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
            buf[196..200].copy_from_slice(&((dir_k as u32) + 1).to_le_bytes());
            let dir_off = 88 + 112 + 8 * dir_k;
            buf[dir_off..dir_off + 4].copy_from_slice(&4096u32.to_le_bytes());
            buf[dir_off + 4..dir_off + 8].copy_from_slice(&dir_size.to_le_bytes());
            buf[340..344].copy_from_slice(&4096u32.to_le_bytes());
            buf[344..348].copy_from_slice(&raw_size.to_le_bytes());
            buf[348..352].copy_from_slice(&368u32.to_le_bytes());
            buf[368..372].copy_from_slice(&1u32.to_le_bytes());
            buf[372..376].copy_from_slice(&2u32.to_le_bytes());
            buf
        };

        for (dir_size, raw_size) in [(0xffff_ffff, 12), (12, 0xffff_ffff)] {
            // Filter 7 exact 389-byte delta (`20 07 05 0c 01` + 384-byte payload) must restore
            // `.pdata` entry `(1, 2, 0)` -> `(1, 3, 0)` on both 32-bit and 64-bit targets.
            let payload = make_f2(dir_size, raw_size, 3);
            assert_eq!(pe_directory(&payload[..], 3), Some((368, 380)));
            let mut delta = vec![0x20, 0x07, 0x05, 0x0c, 0x01];
            delta.extend_from_slice(&payload);
            let decoded = crate::decode(&[] as &[u8], &delta).expect("Filter 7 F2 splice must decode");
            assert_eq!(decoded.len(), 384);
            assert_eq!(u32::from_le_bytes(decoded[368..372].try_into().unwrap()), 1);
            assert_eq!(u32::from_le_bytes(decoded[372..376].try_into().unwrap()), 3);

            // Directory 5 shares `pe_directory` clipping.
            let dir5 = make_f2(dir_size, raw_size, 5);
            assert_eq!(pe_directory(&dir5[..], 5), Some((368, 380)));
        }
    }

    /// `go_functab` at a nonzero header offset must evaluate `at + offsets[4]` only after the
    /// fit check passes, avoiding a checked 32-bit overflow panic (council r21, Astra F3).
    #[test]
    fn go_functab_nonzero_offset_overflow_does_not_panic() {
        // Exact 110-byte Filter 16 delta from council r21 Astra F3:
        // `20 10 00 20 05 17` + 104-byte payload with `at = 32` and `offsets[4] = 0xffffffe0`.
        let mut payload = vec![0u8; 104];
        payload[32..40].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x08]);
        payload[40..48].copy_from_slice(&1u64.to_le_bytes());
        for off in [64, 72, 80, 88] {
            payload[off..off + 8].copy_from_slice(&72u64.to_le_bytes());
        }
        payload[96..104].copy_from_slice(&0xffff_ffe0u64.to_le_bytes());
        assert_eq!(go_functab(&payload[..], 32), None);

        let mut delta = vec![0x20, 0x10, 0x00, 0x20, 0x05, 0x17];
        delta.extend_from_slice(&payload);
        let decoded = crate::decode(&[] as &[u8], &delta).expect("Filter 16 F3 splice must decode");
        assert_eq!(decoded, payload);
    }

    /// Filter 13 (`PE_UNWIND`) must restore `.pdata` identically across whole-buffer, stream,
    /// mutable stream, and mapped stream decoders even when `pdata_range` succeeds and
    /// `pe_layout` returns `None` (e.g. `.pdata` inside an executable section with no non-code
    /// section before its end; council r22, Astra F1).
    #[test]
    fn pe_unwind_streamed_restores_pdata_without_unwind_layout() {
        let mut img = vec![0u8; 65_536];
        img[0..2].copy_from_slice(b"MZ");
        img[60..64].copy_from_slice(&64u32.to_le_bytes());
        img[64..68].copy_from_slice(b"PE\0\0");
        img[68..70].copy_from_slice(&0x8664u16.to_le_bytes());
        img[70..72].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        img[84..86].copy_from_slice(&240u16.to_le_bytes()); // standard optional header
        img[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
        img[196..200].copy_from_slice(&16u32.to_le_bytes());
        // Data directory 3 (.pdata) at 88 + 136 = 224: RVA 0x1000, size 24 (2 entries).
        img[224..228].copy_from_slice(&0x1000u32.to_le_bytes());
        img[228..232].copy_from_slice(&24u32.to_le_bytes());
        // Single executable section (IMAGE_SCN_MEM_EXECUTE = 0x2000_0000) at 88 + 240 = 328,
        // table_end = 368, raw offset = 384, raw size = 128 -> `pdata_range` is `Some((384, 408))`
        // while `pe_layout` finds no non-code section before 408 and returns `None`.
        let sec = 328;
        img[sec + 8..sec + 12].copy_from_slice(&128u32.to_le_bytes());
        img[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        img[sec + 16..sec + 20].copy_from_slice(&128u32.to_le_bytes());
        img[sec + 20..sec + 24].copy_from_slice(&384u32.to_le_bytes());
        img[sec + 36..sec + 40].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        // Coded `.pdata` entry 0: (a = 0x1000, b = 0x40, c = 0x2000) -> restored second word is 0x1040.
        img[384..388].copy_from_slice(&0x1000u32.to_le_bytes());
        img[388..392].copy_from_slice(&0x40u32.to_le_bytes());
        img[392..396].copy_from_slice(&0x2000u32.to_le_bytes());

        assert_eq!(pdata_range(&img[..]), Some((384, 408)));
        assert!(pe_layout(&img[..]).is_none());

        let choice = Choice { filter: PE_UNWIND, go: [0, 0] };
        let mut expected = img.clone();
        choice.apply(&mut expected, 1, false);
        assert_eq!(u32::from_le_bytes(expected[388..392].try_into().unwrap()), 0x1040);

        #[cfg(feature = "std")]
        {
            let mut rng = Rng(0x243f_6a88_85a3_08d3);
            assert!(Undo::plan(choice, &img[..]).is_some());
            assert_eq!(streamed(choice, &img, &mut rng), expected);

            // Build a 1-part segmented Filter 13 delta (`20 0d` + segmented core) against a
            // non-empty base (same image, so Filter 13 also exercises base filtering/restoration).
            let write_varint = |out: &mut Vec<u8>, mut v: u64| loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            };
            let make_segmented = |payload: &[u8], base_len: usize| {
                let mut delta = vec![FILTER_BYTE, u8::try_from(PE_UNWIND).unwrap()];
                crate::framing::segmented_header(&mut delta, base_len as u64, payload.len() as u64);
                delta.push(16); // segment_log = 16 (64 KiB; 1 segment covers 65,536 bytes)
                let body_len = payload.len() as u64 + 6;
                write_varint(&mut delta, 0); // cursor = 0
                write_varint(&mut delta, (body_len << 2) | 2); // layout = 2 (archive group)
                write_varint(&mut delta, 1); // units = 1
                write_varint(&mut delta, 2);
                delta.extend_from_slice(&[0x00, 0x05, 0x00, 0x0c, 0x00, 0x00]);
                delta.extend_from_slice(payload);
                delta
            };

            let base = img.clone();
            let delta = make_segmented(&img, base.len());
            assert_eq!(crate::decode(&base, &delta).unwrap(), expected);

            let mut out_stream = Vec::new();
            crate::decode_stream(&base, &delta[..], &mut out_stream, crate::DecodeOptions::default()).unwrap();
            assert_eq!(out_stream, expected);

            let mut base_mut = base.clone();
            let mut out_mut = Vec::new();
            crate::decode_stream_mut(&mut base_mut, &delta[..], &mut out_mut, crate::DecodeOptions::default()).unwrap();
            assert_eq!(out_mut, expected);
            assert_eq!(base_mut, base, "decode_stream_mut must restore caller base");

            let mut base_mapped = base.clone();
            let mut out_mapped = Vec::new();
            crate::decode_mapped_mut(&mut base_mapped, &delta, &mut out_mapped, crate::DecodeOptions::default()).unwrap();
            assert_eq!(out_mapped, expected);
            assert_eq!(base_mapped, base, "decode_mapped_mut must restore caller base");

            // Also cover disjoint and overlapping base relocations (dir 5) when `pe_layout` is None.
            for (reloc_rva, expect_plan) in [(0x1020u32, true), (0x1004u32, false)] {
                let mut img_rel = img.clone();
                img_rel[240..244].copy_from_slice(&reloc_rva.to_le_bytes());
                img_rel[244..248].copy_from_slice(&12u32.to_le_bytes());
                let rel_off = 384 + (reloc_rva - 0x1000) as usize;
                img_rel[rel_off..rel_off + 4].copy_from_slice(&0x2000u32.to_le_bytes());
                img_rel[rel_off + 4..rel_off + 8].copy_from_slice(&12u32.to_le_bytes());
                img_rel[rel_off + 8..rel_off + 10].copy_from_slice(&0xa010u16.to_le_bytes());
                img_rel[rel_off + 10..rel_off + 12].copy_from_slice(&0xa008u16.to_le_bytes());
                assert!(pe_layout(&img_rel[..]).is_none());
                assert_eq!(Undo::plan(choice, &img_rel[..]).is_some(), expect_plan);

                let d = make_segmented(&img_rel, 0);
                let exp = crate::decode(&[] as &[u8], &d).unwrap();
                let mut out_m = Vec::new();
                crate::decode_stream_mut(&mut [], &d[..], &mut out_m, crate::DecodeOptions::default()).unwrap();
                assert_eq!(out_m, exp);
            }
        }
    }

    /// `macho_unwind_tables` must not overflow or wrap `at` when `data.size()` reaches
    /// `u32::MAX` on 32-bit targets (possible in `decode_stream_mut` via `Decoded::size()`;
    /// council r22, Neon F1).
    #[test]
    fn macho_unwind_tables_32bit_cursor_overflow_matches_across_widths() {
        struct SparseMacho<'a> {
            head: &'a [u8],
            size: usize,
        }
        impl Bytes for SparseMacho<'_> {
            fn size(&self) -> usize {
                self.size
            }
            fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
                if at.checked_add(N)? > self.size {
                    return None;
                }
                let mut out = [0u8; N];
                if at < self.head.len() {
                    let n = (self.head.len() - at).min(N);
                    out[..n].copy_from_slice(&self.head[at..at + n]);
                }
                Some(out)
            }
        }

        let make_header = |count: u32, cmd_len: u32| {
            let mut h = vec![0u8; 256];
            h[0..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
            h[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // ARM64
            h[16..20].copy_from_slice(&count.to_le_bytes());
            h[20..24].copy_from_slice(&0xffff_ffdfu32.to_le_bytes()); // commands_end = 0xffff_ffff
            // Command 0 at offset 32: cmd = 0, len = cmd_len.
            h[32..36].copy_from_slice(&0u32.to_le_bytes());
            h[36..40].copy_from_slice(&cmd_len.to_le_bytes());
            h
        };

        let size = usize::try_from(u32::MAX).unwrap();
        // Variant A: `at = 32, len = 0xffff_ffff` (saturating_add saturated to commands_end).
        let h_a = make_header(1, 0xffff_ffff);
        assert!(macho_unwind_tables(&SparseMacho { head: &h_a, size }).is_none());
        // Variant B: `count = 2, len = 0xffff_ffdf` (advances `at` to `0xffff_ffff`, next `at + 4` overflows).
        let h_b = make_header(2, 0xffff_ffdf);
        assert!(macho_unwind_tables(&SparseMacho { head: &h_b, size }).is_none());

        #[cfg(feature = "std")]
        {
            // Full `decode_stream_mut` reproducer from council r22 Neon F1 (~65.5 KiB delta,
            // declaring `new_len = 0xffff_ffff`): `Undo::plan` runs `macho_unwind_tables` on
            // segment 0 without overflowing on 32-bit, then `undo_hold` rejects the 4 GiB widest
            // part under the 1 MiB memory limit with `Error::TooLarge`.
            let write_varint = |out: &mut Vec<u8>, mut v: u64| loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            };
            for (count, cmd_len) in [(1u32, 0xffff_ffffu32), (2, 0xffff_ffdf)] {
                let mut seg0 = vec![0u8; 65_536];
                seg0[..256].copy_from_slice(&make_header(count, cmd_len));
                let mut delta = vec![FILTER_BYTE, u8::try_from(MACHO_TABLES).unwrap()];
                // `new_len = 0xffff_ffff`, `base_len = 0` -> `head = ((0xffff_ffff << 1) << 4) | 10`.
                write_varint(&mut delta, ((0xffff_ffffu64 << 1) << 4) | (crate::LAYOUT_SEGMENTED << 2) | 0b10);
                delta.push(16); // segment_log = 16 (64 KiB, count = 65_536)
                // Entry 0: 1 unit, archive group carrying seg0.
                write_varint(&mut delta, 0);
                write_varint(&mut delta, ((65_536u64 + 6) << 2) | 2);
                write_varint(&mut delta, 1);
                write_varint(&mut delta, 2);
                delta.extend_from_slice(&[0x00, 0x05, 0x00, 0x0c, 0x00, 0x00]);
                delta.extend_from_slice(&seg0);
                // Entry 1: remaining 65,535 units with empty body (makes widest part exceed 1 MiB).
                write_varint(&mut delta, 0);
                write_varint(&mut delta, 2);
                write_varint(&mut delta, 65_535);
                write_varint(&mut delta, 2);

                let err = crate::decode_stream_mut(
                    &mut [],
                    &delta[..],
                    std::io::sink(),
                    crate::DecodeOptions::default().threads(1).max_memory(Some(1 << 20)),
                )
                .expect_err("oversized widest part must fail cleanly with TooLarge after Undo::plan");
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<Error>()), Some(&Error::TooLarge));
            }
        }
    }

    /// When both `ADDENDS` and `GO_FUNCS` are active on an ELF image, a relocated word can alter
    /// the Go header so `go_functab` only matches after addend restoration. `Undo::plan` must fall
    /// back to whole-output undo rather than silently skipping the Go inverse (council r23, Astra F1).
    #[test]
    fn elf_addends_with_go_funcs_restores_go_when_reloc_alters_header() {
        const SEG: usize = 65_536;
        // Build an ELF64 with section headers at 0x40, RELA at 0x10000, and a disjoint writable
        // PROGBITS section at 0x20000 holding a Go 1.20+ header + function table whose count word
        // at `go_off + 8` is targeted by a RELA entry with addend 2.
        let mut plain = vec![0u8; 3 * SEG];
        plain[..6].copy_from_slice(b"\x7fELF\x02\x01");
        plain[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // x86-64
        plain[0x28..0x30].copy_from_slice(&0x40u64.to_le_bytes()); // e_shoff
        plain[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        plain[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes()); // null, RELA, PROGBITS(W), STRTAB
        plain[0x3e..0x40].copy_from_slice(&3u16.to_le_bytes());

        let rela_off = SEG;
        let data_off = 2 * SEG;
        let data_vaddr = 0x20000u64;
        let go_off = data_off;
        // Section 1: SHT_RELA (1 entry targeting `data_vaddr + 8`, addend = 2).
        let sh1 = 0x40 + 64;
        plain[sh1 + 4..sh1 + 8].copy_from_slice(&4u32.to_le_bytes());
        plain[sh1 + 0x18..sh1 + 0x20].copy_from_slice(&(rela_off as u64).to_le_bytes());
        plain[sh1 + 0x20..sh1 + 0x28].copy_from_slice(&24u64.to_le_bytes());
        plain[sh1 + 0x38..sh1 + 0x40].copy_from_slice(&24u64.to_le_bytes());
        // Section 2: SHT_PROGBITS | SHF_WRITE covering `data_off..data_off + 512`.
        let sh2 = 0x40 + 128;
        plain[sh2 + 4..sh2 + 8].copy_from_slice(&1u32.to_le_bytes());
        plain[sh2 + 8..sh2 + 16].copy_from_slice(&1u64.to_le_bytes()); // SHF_WRITE
        plain[sh2 + 0x10..sh2 + 0x18].copy_from_slice(&data_vaddr.to_le_bytes());
        plain[sh2 + 0x18..sh2 + 0x20].copy_from_slice(&(data_off as u64).to_le_bytes());
        plain[sh2 + 0x20..sh2 + 0x28].copy_from_slice(&512u64.to_le_bytes());
        // Section 3: SHT_STRTAB at 0x200.
        let sh3 = 0x40 + 192;
        plain[sh3 + 4..sh3 + 8].copy_from_slice(&3u32.to_le_bytes());
        plain[sh3 + 0x18..sh3 + 0x20].copy_from_slice(&0x200u64.to_le_bytes());
        plain[sh3 + 0x20..sh3 + 0x28].copy_from_slice(&16u64.to_le_bytes());

        // RELA entry: r_offset = data_vaddr + 8 (`go_off + 8`), r_info = R_X86_64_RELATIVE (8), r_addend = 2.
        plain[rela_off..rela_off + 8].copy_from_slice(&(data_vaddr + 8).to_le_bytes());
        plain[rela_off + 8..rela_off + 16].copy_from_slice(&8u64.to_le_bytes());
        plain[rela_off + 16..rela_off + 24].copy_from_slice(&2u64.to_le_bytes());

        // Valid Go 1.20+ header at `go_off` with count = 2 (equals r_addend, so forward addend
        // subtraction zeroes `go_off + 8` and hides the Go table before addends are restored).
        plain[go_off..go_off + 8].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        plain[go_off + 8..go_off + 16].copy_from_slice(&2u64.to_le_bytes()); // count = 2
        for (k, off) in [(3usize, 72u64), (4, 72), (5, 72), (6, 72), (7, 80)] {
            plain[go_off + 8 + 8 * k..go_off + 16 + 8 * k].copy_from_slice(&off.to_le_bytes());
        }
        // Function table at `go_off + 80` (3 entries = 24 bytes): nonzero first code offset so
        // skipping the Go inverse leaves entry 1 visibly wrong.
        let ft = go_off + 80;
        plain[ft..ft + 4].copy_from_slice(&0x100u32.to_le_bytes());
        plain[ft + 4..ft + 8].copy_from_slice(&24u32.to_le_bytes());
        plain[ft + 8..ft + 12].copy_from_slice(&0x250u32.to_le_bytes());
        plain[ft + 12..ft + 16].copy_from_slice(&64u32.to_le_bytes());
        plain[ft + 16..ft + 20].copy_from_slice(&0x400u32.to_le_bytes());

        let write_varint = |out: &mut Vec<u8>, mut v: u64| loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        };

        for base_filter in [ELF_RELA, ELF_TABLES] {
            let choice = Choice { filter: base_filter | (ADDENDS << 1) | GO_FUNCS, go: [0, go_off] };
            let mut coded = plain.clone();
            choice.apply(&mut coded, 1, true);
            // Confirm forward filtering zeroed `go_off + 8` so early `go_functab` returns `None`.
            assert_eq!(u64::from_le_bytes(coded[go_off + 8..go_off + 16].try_into().unwrap()), 0);
            assert!(go_functab(&coded[..], go_off).is_none());
            // `Undo::plan` must decline incremental undo because `relocated` and `GO_FUNCS` are both active.
            #[cfg(feature = "std")]
            assert!(Undo::plan(choice, &coded[..]).is_none());

            let mut delta = vec![FILTER_BYTE];
            write(choice, &mut delta);
            write_varint(&mut delta, ((coded.len() as u64) << 5) | (crate::LAYOUT_SEGMENTED << 2) | 0b10);
            delta.push(16); // segment_log = 16 (64 KiB, 3 segments)
            for k in 0..3 {
                let seg = &coded[k * SEG..(k + 1) * SEG];
                let entry = crate::encode_with(&[] as &[u8], seg, crate::Options::level(1));
                write_varint(&mut delta, 0);
                write_varint(&mut delta, (((entry.len() + 1) as u64) << 2) | crate::LAYOUT_SEGMENTED);
                write_varint(&mut delta, 1);
                write_varint(&mut delta, crate::LAYOUT_SEGMENTED);
                delta.push(0); // base slice len = 0
                delta.extend_from_slice(&entry);
            }

            let decoded = crate::decode(&[] as &[u8], &delta).unwrap();
            assert_eq!(decoded, plain);
            assert_eq!(u32::from_le_bytes(decoded[ft + 8..ft + 12].try_into().unwrap()), 0x250);

            #[cfg(feature = "std")]
            for threads in [1usize, 2] {
                let opts = crate::DecodeOptions::default().threads(threads);
                let mut stream_out = Vec::new();
                crate::decode_stream(&[] as &[u8], &delta[..], &mut stream_out, opts).unwrap();
                assert_eq!(stream_out, plain);

                let mut mut_out = Vec::new();
                let mut empty_base = Vec::new();
                crate::decode_stream_mut(&mut empty_base, &delta[..], &mut mut_out, opts).unwrap();
                assert_eq!(mut_out, plain);

                let mut mapped_out = Vec::new();
                crate::decode_mapped_mut(&mut empty_base, &delta, &mut mapped_out, opts).unwrap();
                assert_eq!(mapped_out, plain);
            }
        }
    }

    /// `two_ranges` and both unwind filters (`ELF_TABLES` and `MACHO_TABLES`) must handle
    /// equal-start disjoint ranges where one or both slices are empty without panicking in
    /// debug or release builds (council r23, Astra F2).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn two_ranges_and_unwind_filters_handle_equal_start_empty_ranges() {
        let mut buf = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        {
            let (a, b) = two_ranges(&mut buf, 4..4, 4..10);
            assert_eq!(a, []);
            assert_eq!(b, &[4, 5, 6, 7, 8, 9]);
        }
        {
            let (a, b) = two_ranges(&mut buf, 4..10, 4..4);
            assert_eq!(a, &[4, 5, 6, 7, 8, 9]);
            assert_eq!(b, []);
        }
        {
            let (a, b) = two_ranges(&mut buf, 4..4, 4..4);
            assert!(a.is_empty() && b.is_empty());
        }
        {
            let (a, b) = two_ranges(&mut buf, 0..4, 4..10);
            assert_eq!(a, &[0, 1, 2, 3]);
            assert_eq!(b, &[4, 5, 6, 7, 8, 9]);
        }
        {
            let (a, b) = two_ranges(&mut buf, 4..10, 0..4);
            assert_eq!(a, &[4, 5, 6, 7, 8, 9]);
            assert_eq!(b, &[0, 1, 2, 3]);
        }

        let write_varint = |out: &mut Vec<u8>, mut v: u64| loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        };
        let wrap_segmented = |filter_id: u64, payload: &[u8]| {
            let entry = crate::encode_with(&[] as &[u8], payload, crate::Options::level(1));
            let mut delta = vec![FILTER_BYTE, u8::try_from(filter_id).unwrap()];
            write_varint(&mut delta, ((payload.len() as u64) << 5) | (crate::LAYOUT_SEGMENTED << 2) | 0b10);
            delta.push(16); // 64 KiB
            write_varint(&mut delta, 0);
            write_varint(&mut delta, (((entry.len() + 1) as u64) << 2) | crate::LAYOUT_SEGMENTED);
            write_varint(&mut delta, 1);
            write_varint(&mut delta, crate::LAYOUT_SEGMENTED);
            delta.push(0); // base slice len = 0
            delta.extend_from_slice(&entry);
            delta
        };

        // 1. ELF unwind (`ELF_TABLES`): 12-byte `.eh_frame_hdr` at `hdr..hdr+12` touching
        //    `.eh_frame` at `hdr+12..hdr+64` -> `u.table == frames.0` (0-entry clamped table).
        let mut elf = vec![0u8; 4096];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
        elf[0x28..0x30].copy_from_slice(&0x40u64.to_le_bytes());
        elf[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes());
        elf[0x3e..0x40].copy_from_slice(&3u16.to_le_bytes());
        let names_off = 0x200usize;
        let names = b"\0.eh_frame_hdr\0.eh_frame\0";
        elf[names_off..names_off + names.len()].copy_from_slice(names);
        let hdr_off = 0x300usize;
        let frames_off = hdr_off + 12;
        // Section 1: `.eh_frame_hdr` (12 bytes)
        let sh1 = 0x40 + 64;
        elf[sh1..sh1 + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[sh1 + 4..sh1 + 8].copy_from_slice(&1u32.to_le_bytes());
        elf[sh1 + 0x10..sh1 + 0x18].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[sh1 + 0x18..sh1 + 0x20].copy_from_slice(&(hdr_off as u64).to_le_bytes());
        elf[sh1 + 0x20..sh1 + 0x28].copy_from_slice(&12u64.to_le_bytes());
        // Section 2: `.eh_frame` starting right at `hdr_off + 12` (64 bytes)
        let sh2 = 0x40 + 128;
        elf[sh2..sh2 + 4].copy_from_slice(&15u32.to_le_bytes());
        elf[sh2 + 4..sh2 + 8].copy_from_slice(&1u32.to_le_bytes());
        elf[sh2 + 0x10..sh2 + 0x18].copy_from_slice(&0x100cu64.to_le_bytes());
        elf[sh2 + 0x18..sh2 + 0x20].copy_from_slice(&(frames_off as u64).to_le_bytes());
        elf[sh2 + 0x20..sh2 + 0x28].copy_from_slice(&64u64.to_le_bytes());
        // Section 3: `.shstrtab`
        let sh3 = 0x40 + 192;
        elf[sh3 + 4..sh3 + 8].copy_from_slice(&3u32.to_le_bytes());
        elf[sh3 + 0x18..sh3 + 0x20].copy_from_slice(&(names_off as u64).to_le_bytes());
        elf[sh3 + 0x20..sh3 + 0x28].copy_from_slice(&(names.len() as u64).to_le_bytes());
        elf[hdr_off..hdr_off + 4].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);

        let u = unwind_tables(&elf[..]).expect("ELF unwind tables recognized");
        assert_eq!((u.table, u.entries, u.frames), (frames_off, 0, (frames_off, frames_off + 64)));
        let elf_delta = wrap_segmented(ELF_TABLES, &elf);
        assert_eq!(crate::decode(&[] as &[u8], &elf_delta).unwrap(), elf);
        #[cfg(feature = "std")]
        {
            let mut out = Vec::new();
            crate::decode_stream_mut(&mut [], &elf_delta[..], &mut out, crate::DecodeOptions::default().threads(1)).unwrap();
            assert_eq!(out, elf);
        }

        // 2. Mach-O unwind (`MACHO_TABLES`): empty `__unwind_info` (`0x200..0x200`) at the start
        //    of nonempty `__eh_frame` (`0x200..0x240`).
        let mut macho = vec![0u8; 4096];
        macho[0..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        macho[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        macho[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        let cmd_len = 72u32 + 2 * 80;
        macho[20..24].copy_from_slice(&cmd_len.to_le_bytes()); // sizeofcmds
        macho[32..36].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        macho[36..40].copy_from_slice(&cmd_len.to_le_bytes());
        macho[40..46].copy_from_slice(b"__TEXT");
        macho[56..64].copy_from_slice(&0x1_0000_0000u64.to_le_bytes()); // vmaddr
        macho[96..100].copy_from_slice(&2u32.to_le_bytes()); // nsects = 2
        // Section 0: `__unwind_info`, offset = 0x200, size = 0.
        let s0 = 32 + 72;
        macho[s0..s0 + 13].copy_from_slice(b"__unwind_info");
        macho[s0 + 16..s0 + 22].copy_from_slice(b"__TEXT");
        macho[s0 + 40..s0 + 48].copy_from_slice(&0u64.to_le_bytes());
        macho[s0 + 48..s0 + 52].copy_from_slice(&0x200u32.to_le_bytes());
        // Section 1: `__eh_frame`, offset = 0x200, size = 64.
        let s1 = s0 + 80;
        macho[s1..s1 + 10].copy_from_slice(b"__eh_frame");
        macho[s1 + 16..s1 + 22].copy_from_slice(b"__TEXT");
        macho[s1 + 32..s1 + 40].copy_from_slice(&0x1_0000_0200u64.to_le_bytes());
        macho[s1 + 40..s1 + 48].copy_from_slice(&64u64.to_le_bytes());
        macho[s1 + 48..s1 + 52].copy_from_slice(&0x200u32.to_le_bytes());

        let m = macho_unwind_tables(&macho[..]).expect("Mach-O unwind tables recognized");
        assert_eq!(m.info, (0x200, 0x200));
        assert_eq!(m.frames, Some((0x200, 0x240, 0x1_0000_0200)));
        let macho_delta = wrap_segmented(MACHO_TABLES, &macho);
        assert_eq!(crate::decode(&[] as &[u8], &macho_delta).unwrap(), macho);
        #[cfg(feature = "std")]
        {
            let mut out = Vec::new();
            crate::decode_stream_mut(&mut [], &macho_delta[..], &mut out, crate::DecodeOptions::default().threads(1)).unwrap();
            assert_eq!(out, macho);
        }
    }

    /// `pe_unwind_in` and `pe_info` must not overflow 32-bit `usize` arithmetic when operating on
    /// a short streamed tail slice whose logical file origin `at` is near `usize::MAX`
    /// (council r23, Astra F5).
    #[test]
    fn pe_unwind_in_near_usize_max_origin_does_not_overflow() {
        let rva_base = 0x1000u32;
        let make_layout = |origin: usize| PeLayout {
            sections: vec![PeSection { address: rva_base, raw: origin, raw_size: 256, code: false }],
            pdata: (origin + 244, origin + 256),
            fixed: vec![(0, 64), (origin + 244, origin + 256)],
            span: (origin, origin + 256),
        };

        // Case 1: record at `o = origin + 240`, `codes = 255` -> relative body length is 516,
        // so `o + body` would overflow `usize` if formed before `layout.at` when `origin` is
        // `usize::MAX - 256` (on both 32-bit and 64-bit).
        for origin in [u32::MAX as usize - 256, usize::MAX - 256] {
            let layout = make_layout(origin);
            let mut tail1 = vec![0u8; 256];
            tail1[244..248].copy_from_slice(&0x2000u32.to_le_bytes()); // begin
            tail1[248..252].copy_from_slice(&0x2010u32.to_le_bytes()); // end
            tail1[252..256].copy_from_slice(&(rva_base + 240).to_le_bytes()); // unwind RVA -> o = origin + 240
            tail1[240] = 1; // version 1, flags 0
            tail1[242] = 255; // codes = 255 -> body = 516
            let before1 = tail1.clone();
            assert_eq!(pe_unwind_in(&mut tail1, origin, &layout, (false, false), 256), Ok(true));
            assert_eq!(tail1, before1);
        }

        // Case 2: valid unwind record + `FuncInfo` whose 8-byte unwind map ends at `origin + 244`
        // (`u32::MAX - 12`, which is `usize::MAX - 12` on 32-bit, within 23 bytes of `usize::MAX`),
        // exercising `n.saturating_add(m.1 - m.0)` in `pe_info` without `Pieces::key` saturating.
        let origin = u32::MAX as usize - 256;
        let layout = make_layout(origin);
        let mut tail2 = vec![0u8; 256];
        // .pdata entry at 244..256 pointing to unwind record at offset 0 (`rva_base`).
        tail2[244..248].copy_from_slice(&0x3000u32.to_le_bytes()); // function begin
        tail2[248..252].copy_from_slice(&0x3100u32.to_le_bytes()); // function end
        tail2[252..256].copy_from_slice(&rva_base.to_le_bytes()); // unwind record at offset 0
        // Unwind record at 0..12: flags = 1 (EHANDLER -> extra = 8), codes = 0, FuncInfo RVA at +8.
        tail2[0] = (1 << 3) | 1;
        tail2[4..8].copy_from_slice(&0x4000u32.to_le_bytes()); // handler RVA
        tail2[8..12].copy_from_slice(&(rva_base + 64).to_le_bytes()); // FuncInfo RVA -> offset 64
        // FuncInfo at 64..104: magic 0x1993_0522, 1 unwind-map entry at offset 236..244 (`origin + 236..origin + 244`).
        tail2[64..68].copy_from_slice(&0x1993_0522u32.to_le_bytes());
        tail2[68..72].copy_from_slice(&1u32.to_le_bytes()); // unwind map count = 1
        tail2[72..76].copy_from_slice(&(rva_base + 236).to_le_bytes()); // unwind map RVA -> offset 236..244
        // Unwind map entry at 236..244 (action at +4 = 0x3080).
        tail2[240..244].copy_from_slice(&0x3080u32.to_le_bytes());

        let orig2 = tail2.clone();
        assert_eq!(pe_unwind_in(&mut tail2, origin, &layout, (true, false), 256), Ok(true));
        assert_ne!(tail2, orig2, "FuncInfo and map should be rewritten");
        assert_eq!(pe_unwind_in(&mut tail2, origin, &layout, (false, false), 256), Ok(true));
        assert_eq!(tail2, orig2, "forward + inverse round-trip near u32::MAX / 32-bit usize::MAX must match");
    }

    /// Filter 11 (`unwind_tables`) treats the ELF header `0..0x40` with the same half-open
    /// non-overlap test (`a.1 <= b.0 || b.1 <= a.0`) as the other fixed ranges: an empty
    /// `.eh_frame` at offset `0` (origin) or `0x40` (upper endpoint) is accepted and
    /// `.eh_frame_hdr`'s columns are rewritten, whereas an empty `.eh_frame` strictly inside
    /// `0..0x40` (e.g. `0x20`) overlaps it and leaves `.eh_frame_hdr` untouched (council r25,
    /// Astra F2 / Opus B1).
    #[test]
    fn elf_unwind_empty_eh_frame_origin_interior_and_header_end() {
        const HDR_OFF: usize = 0x40;
        const HDR_LEN: usize = 12 + 2 * 8; // 2 entries
        const STR_OFF: usize = 0x60;
        const SHDR_OFF: usize = 0x90;
        const IMG_LEN: usize = SHDR_OFF + 4 * 64;
        const X0: u32 = 0x100;
        const F0: u32 = 0x200;
        const X1: u32 = 0x150;
        const F1: u32 = 0x240;

        let make_elf = |eh_frame_off: u64| {
            let mut img = vec![0u8; IMG_LEN];
            // Little-endian ELF64 header (`0..0x40`).
            img[0..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1]);
            img[0x28..0x30].copy_from_slice(&(SHDR_OFF as u64).to_le_bytes()); // e_shoff
            img[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
            img[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes()); // e_shnum
            img[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx = 1

            // `.eh_frame_hdr` at `0x40..0x5c`: version 1, 2 entries `(X0, F0)` and `(X1, F1)`.
            img[HDR_OFF..HDR_OFF + 4].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);
            img[HDR_OFF + 8..HDR_OFF + 12].copy_from_slice(&2u32.to_le_bytes());
            img[HDR_OFF + 12..HDR_OFF + 16].copy_from_slice(&X0.to_le_bytes());
            img[HDR_OFF + 16..HDR_OFF + 20].copy_from_slice(&F0.to_le_bytes());
            img[HDR_OFF + 20..HDR_OFF + 24].copy_from_slice(&X1.to_le_bytes());
            img[HDR_OFF + 24..HDR_OFF + 28].copy_from_slice(&F1.to_le_bytes());

            // `.shstrtab` at `0x60`.
            let names = b"\0.shstrtab\0.eh_frame_hdr\0.eh_frame\0";
            img[STR_OFF..STR_OFF + names.len()].copy_from_slice(names);

            let write_shdr = |buf: &mut [u8], idx: usize, name: u32, sh_type: u32, off: u64, size: u64| {
                let s = SHDR_OFF + idx * 64;
                buf[s..s + 4].copy_from_slice(&name.to_le_bytes());
                buf[s + 4..s + 8].copy_from_slice(&sh_type.to_le_bytes());
                buf[s + 0x18..s + 0x20].copy_from_slice(&off.to_le_bytes());
                buf[s + 0x20..s + 0x28].copy_from_slice(&size.to_le_bytes());
            };
            // Section 1: `.shstrtab`
            write_shdr(&mut img, 1, 1, 3, STR_OFF as u64, names.len() as u64);
            // Section 2: `.eh_frame_hdr`
            write_shdr(&mut img, 2, 11, 1, HDR_OFF as u64, HDR_LEN as u64);
            // Section 3: empty `.eh_frame` (`SHT_PROGBITS`, size 0) at `eh_frame_off`.
            write_shdr(&mut img, 3, 25, 1, eh_frame_off, 0);
            img
        };

        let read_entry1 = |img: &[u8]| {
            (
                u32::from_le_bytes(img[HDR_OFF + 20..HDR_OFF + 24].try_into().unwrap()),
                u32::from_le_bytes(img[HDR_OFF + 24..HDR_OFF + 28].try_into().unwrap()),
            )
        };

        // Origin (0) and upper endpoint (0x40): accepted; entry 1 is delta-coded and restored.
        for off in [0u64, 0x40] {
            let orig = make_elf(off);
            let off_usize = usize::try_from(off).unwrap();
            let u = unwind_tables(&orig[..]).expect("empty .eh_frame at header endpoint must be accepted");
            assert_eq!(u.frames, (off_usize, off_usize));
            assert_eq!(u.entries, 2);

            let mut coded = orig.clone();
            unwind(&mut coded, true).unwrap();
            assert_eq!(read_entry1(&coded), (X1.wrapping_sub(X0), F1.wrapping_sub(F0)));

            // Whole-buffer inverse.
            let mut restored = coded.clone();
            unwind(&mut restored, false).unwrap();
            assert_eq!(restored, orig);

            // Inverse directly on raw `(X0, F0), (X1, F1)` sums entry 1 by `(X0, F0)`.
            let mut summed = orig.clone();
            unwind(&mut summed, false).unwrap();
            assert_eq!(read_entry1(&summed), (X1.wrapping_add(X0), F1.wrapping_add(F0)));

            // Streamed Undo::plan + Undo::advance matches whole-buffer inverse.
            #[cfg(feature = "std")]
            {
                let choice = Choice { filter: ELF_TABLES, go: [0; 2] };
                let mut undo = Undo::plan(choice, &coded[..]).expect("streamed plan for empty .eh_frame");
                let mut streamed = coded.clone();
                undo.advance(&mut streamed, 0, IMG_LEN, crate::Lim::none(usize::MAX)).unwrap();
                assert_eq!(streamed, orig);
            }
        }

        // Interior empty range (0x20): overlaps 0..0x40, so rejected and table stays unchanged.
        let interior = make_elf(0x20);
        assert!(unwind_tables(&interior[..]).is_none());
        let mut fwd = interior.clone();
        unwind(&mut fwd, true).unwrap();
        assert_eq!(fwd, interior);
        assert_eq!(read_entry1(&fwd), (X1, F1));
        let mut inv = interior.clone();
        unwind(&mut inv, false).unwrap();
        assert_eq!(inv, interior);
        assert_eq!(read_entry1(&inv), (X1, F1));
        #[cfg(feature = "std")]
        {
            let choice = Choice { filter: ELF_TABLES, go: [0; 2] };
            let mut undo = Undo::plan(choice, &interior[..]).expect("streamed plan for interior empty .eh_frame");
            let mut streamed = interior.clone();
            undo.advance(&mut streamed, 0, IMG_LEN, crate::Lim::none(usize::MAX)).unwrap();
            assert_eq!(streamed, interior);
            assert_eq!(read_entry1(&streamed), (X1, F1));
        }
    }

    /// A `Pieces` key starting at or past 2^32 (`u64::MAX`) must short-circuit every overlap query
    /// in O(1) via `self.1 == u32::MAX as usize`, even when another piece starts at exactly
    /// 2^32 - 1 (same upper 32 bits in `sort_by_high`), in either input order
    /// (council r26, Neon B1 / Opus E1 / Astra F2).
    #[test]
    fn pieces_sentinel_tie_at_4_gib_minus_one() {
        let low = Pieces::key((0x100, 0x128));
        let edge = (u64::from(u32::MAX) << 32) | 0x28;
        let over = u64::MAX;
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(Pieces::key((0xFFFF_FFFF, 0xFFFF_FFFF + 40)), edge);
            assert_eq!(Pieces::key((1usize << 32, (1usize << 32) + 40)), over);
        }

        for once in [false, true] {
            for keys in [vec![low, over, edge], vec![low, edge, over]] {
                let pieces = Pieces::new(keys, once);
                assert_eq!(pieces.1, u32::MAX as usize);
                assert!(pieces.overlap((0x200, 0x228), None));
                assert!(pieces.overlap((0x100, 0x128), Some((0x100, 0x128))));
            }
            // Control without a `>= 2^32` sentinel: low queries still work normally.
            let control = Pieces::new(vec![low, edge], once);
            assert_eq!(control.1, 40);
            assert!(!control.overlap((0x200, 0x228), None));
            assert!(!control.overlap((0x100, 0x128), Some((0x100, 0x128))));
            assert!(control.overlap((0x100, 0x128), None));
        }
    }

    /// Filter 13 `FuncInfo` candidates initialize the running maximum `last` to `0` (`w > last`),
    /// so a first candidate with `w = 0` is excluded from rewriting even when found in a section
    /// with `VirtualAddress = 0` and valid magic, while still entering `headers`; any found
    /// candidate whose magic fails also enters `headers` and advances `last` (council r26, Astra F1).
    #[test]
    fn pe_unwind_funcinfo_initial_zero_and_magic_fail_advance_last() {
        let mut img = vec![0u8; 0x400];
        let put32 = |buf: &mut [u8], at: usize, v: u32| buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let get32 = |buf: &[u8], at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());

        // Minimal PE32+ x86-64 headers at `0x80`, 1 non-code section at VA 0 -> raw `0x200..0x400`.
        img[0..2].copy_from_slice(b"MZ");
        let p = 0x80usize;
        put32(&mut img, 0x3c, p as u32);
        img[p..p + 4].copy_from_slice(b"PE\0\0");
        img[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        img[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes());
        img[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
        let opt = p + 24;
        img[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        put32(&mut img, opt + 108, 16);
        put32(&mut img, opt + 136, 0x1c0); // `.pdata` RVA -> file offset `0x3c0`
        put32(&mut img, opt + 140, 48);    // 4 entries (`0x3c0..0x3f0`)
        let sh = opt + 240;
        put32(&mut img, sh + 8, 0x200);
        put32(&mut img, sh + 12, 0);       // VirtualAddress = 0
        put32(&mut img, sh + 16, 0x200);
        put32(&mut img, sh + 20, 0x200);   // PointerToRawData = 0x200
        put32(&mut img, sh + 36, 0x4000_0040); // non-code

        let write_entry = |buf: &mut [u8], idx: usize, begin: u32, unwind_rva: u32, w: u32| {
            let e = 0x3c0 + idx * 12;
            put32(buf, e, begin);
            put32(buf, e + 4, begin + 0x100);
            put32(buf, e + 8, unwind_rva);
            let rec = 0x200 + unwind_rva as usize;
            buf[rec] = 1 << 3; // EHANDLER (`x = 8`), 0 unwind codes
            put32(buf, rec + 4, 0x900); // handler RVA
            put32(buf, rec + 8, w);     // handler data word (`FuncInfo` RVA)
        };

        // Entry 0: `w0 = 0` (valid magic at fo `0x200`, IP map at RVA `0x040` -> fo `0x240`).
        write_entry(&mut img, 0, 0x1000, 0x060, 0);
        put32(&mut img, 0x200, 0x1993_0520);
        put32(&mut img, 0x200 + 20, 1);
        put32(&mut img, 0x200 + 24, 0x040);
        put32(&mut img, 0x240, 0x1234);

        // Entry 1: `w1 = 0x100` (INVALID magic at fo `0x300`) -> still advances `last = 0x100`.
        write_entry(&mut img, 1, 0x2000, 0x080, 0x100);
        put32(&mut img, 0x300, 0xDEAD_BEEF);

        // Entry 2: `w2 = 0x0c0 <= last (0x100)` (valid magic at fo `0x2c0`, IP map at fo `0x250`).
        write_entry(&mut img, 2, 0x3000, 0x0a0, 0x0c0);
        put32(&mut img, 0x2c0, 0x1993_0520);
        put32(&mut img, 0x2c0 + 20, 1);
        put32(&mut img, 0x2c0 + 24, 0x050);
        put32(&mut img, 0x250, 0x3456);

        // Entry 3: `w3 = 0x140 > last (0x100)` (valid magic at fo `0x340`, IP map at fo `0x380`).
        write_entry(&mut img, 3, 0x4000, 0x0b0, 0x140);
        put32(&mut img, 0x340, 0x1993_0520);
        put32(&mut img, 0x340 + 20, 1);
        put32(&mut img, 0x340 + 24, 0x180);
        put32(&mut img, 0x380, 0x4567);

        // Forward: `w0` and `w2` are excluded; `w3` is rewritten.
        let mut coded = img.clone();
        pe_unwind(&mut coded, true);
        assert_eq!(get32(&coded, 0x240), 0x1234, "w0 = 0 IP map field must not be rewritten");
        assert_eq!(get32(&coded, 0x218), 0x040, "w0 = 0 map offset must not be rewritten");
        assert_eq!(get32(&coded, 0x250), 0x3456, "w2 <= last (from magic-failing w1) must not be rewritten");
        assert_eq!(get32(&coded, 0x2d8), 0x050, "w2 map offset must not be rewritten");
        assert_eq!(get32(&coded, 0x380), 0x4567u32.wrapping_sub(0x4000), "w3 > last IP map field must be rewritten");
        assert_eq!(get32(&coded, 0x358), 0x180u32.wrapping_sub(0x140), "w3 > last map offset must be rewritten");

        // Inverse round-trip restores the exact image.
        let mut restored = coded.clone();
        pe_unwind(&mut restored, false);
        assert_eq!(restored, img);

        // Direct inverse with already-restored record words (as in `coded`) but raw FuncInfo
        // header/map words: `w0 = 0` and `w2 <= last` stay untouched (unlike adding `s`), while
        // `w3 > last` restores its map offset and adds `s3 = 0x4000` to its IP map field.
        let mut direct_inv = coded.clone();
        put32(&mut direct_inv, 0x380, 0x4567); // raw IP field for w3
        pe_unwind(&mut direct_inv, false);
        assert_eq!(get32(&direct_inv, 0x240), 0x1234, "w0 = 0 must stay untouched on inverse");
        assert_eq!(get32(&direct_inv, 0x250), 0x3456, "w2 <= last must stay untouched on inverse");
        assert_eq!(get32(&direct_inv, 0x380), 0x4567u32.wrapping_add(0x4000), "w3 > last must invert");

        // `w0 = 0`'s header (`0x200..0x228`) still belongs to `headers`: if `w3`'s IP map points
        // inside `0x200..0x228` (`0x220..0x228`), `w3`'s map rewrite is suppressed.
        let mut overlap = img.clone();
        put32(&mut overlap, 0x340 + 24, 0x020); // RVA 0x020 -> fo 0x220..0x228 (inside w0's header)
        put32(&mut overlap, 0x220, 0x5678);
        let mut overlap_coded = overlap.clone();
        pe_unwind(&mut overlap_coded, true);
        assert_eq!(get32(&overlap_coded, 0x220), 0x5678, "w0 = 0 header must remain protected in headers");
        assert_eq!(get32(&overlap_coded, 0x358), 0x020u32.wrapping_sub(0x140), "w3 own header offset still rewrites");
    }

    /// Filter 13 must keep a non-stepped 4-byte blocking piece whenever `layout.at(rva, 4)`
    /// succeeds but `layout.at(rva, body + extra)` fails, so forward record steps or `FuncInfo`
    /// writes cannot alter the 4-byte discovery header and admit a new overlapping record on
    /// inverse (council r27, Astra F1).
    #[test]
    fn pe_unwind_non_fitting_discovery_header_is_invertible() {
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());

        // Astra F1 small 3-entry PE32+ witness: record C starts at 0x384 (inside B's handler word
        // at 0x384..0x388) with codes = 0xff so its 516-byte extent does not fit.
        let mut img = vec![0u8; 0x400];
        img[0..2].copy_from_slice(b"MZ");
        put32(&mut img, 0x3c, 0x80);
        img[0x80..0x84].copy_from_slice(b"PE\0\0");
        put16(&mut img, 0x84, 0x8664);
        put16(&mut img, 0x86, 1);
        put16(&mut img, 0x94, 240);
        put16(&mut img, 0x98, 0x20b);
        put32(&mut img, 0x98 + 108, 16);
        put32(&mut img, 0x98 + 136, 0x11c0);
        put32(&mut img, 0x98 + 140, 36);
        let sh = 0x98 + 240;
        put32(&mut img, sh + 8, 0x200);
        put32(&mut img, sh + 12, 0x1000);
        put32(&mut img, sh + 16, 0x200);
        put32(&mut img, sh + 20, 0x200);
        put32(&mut img, 0x3c8, 0x1160);
        put32(&mut img, 0x3d4, 0x1180);
        put32(&mut img, 0x3e0, 0x1184);
        let rec = [0x08u8, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0];
        img[0x360..0x36c].copy_from_slice(&rec);
        img[0x380..0x38c].copy_from_slice(&rec);

        let mut coded = img.clone();
        pe_unwind(&mut coded, true);
        // C's 4-byte blocking piece [0x384, 0x388) prevents B's handler at 0x384..0x388 from being
        // stepped, keeping byte 0x386 == 0xff in both directions.
        assert_eq!(coded[0x386], 0xff);
        let mut restored = coded.clone();
        pe_unwind(&mut restored, false);
        assert_eq!(restored, img);

        // Also check full Choice::apply_limited forward + inverse (Filter 13 = pe_all).
        let choice = Choice { filter: PE_UNWIND, go: [0; 2] };
        let mut full = img.clone();
        choice.apply_limited(&mut full, 0, true, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(full[0x386], 0xff);
        choice.apply_limited(&mut full, 1, false, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(full, img);
    }

    /// Filter 29 (`PE_UNWIND | GO_FUNCS`) must refuse a base when stepping Go's function table
    /// first would introduce a PE unwind layout where none existed before Go (which necessarily
    /// violates `go[0] >= span.1` and would bypass preflight checks and scratch reservation),
    /// rolling back Go so caller bytes are untouched, while ordinary no-layout and already-disjoint
    /// Go bases keep round-tripping (council r28, Astra F1).
    #[test]
    fn filter29_go_cannot_introduce_pe_unwind_layout() {
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

        // Astra R28 F1 witness: directory 3 at 0x120 starts unmapped (RVA 0x21c0, size 24);
        // Go header at 0xa0 has table at 0x118 with pair 0 = (0x1000, 0) and pair 1 = directory 3,
        // so forward Go stepping changes directory 3 to (0x11c0, 24) (mapped at [0x3c0, 0x3d8)).
        let mut img = vec![0u8; 0x400];
        img[0..2].copy_from_slice(b"MZ");
        put32(&mut img, 0x3c, 0x80);
        img[0x80..0x84].copy_from_slice(b"PE\0\0");
        put16(&mut img, 0x84, 0x8664);
        put16(&mut img, 0x86, 1);
        put16(&mut img, 0x94, 240);
        put16(&mut img, 0x98, 0x20b);
        put32(&mut img, 0x98 + 108, 16);
        // Go 1.20+ header at 0xa0 (does not overwrite PE optional magic at 0x98 or num dirs at 0x104).
        img[0xa0..0xa8].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        put64(&mut img, 0xa0 + 8, 1); // nfunc = 1
        for k in 0..5 {
            put64(&mut img, 0xa0 + 32 + 8 * k, 0x78); // functab at 0x118
        }
        put32(&mut img, 0x118, 0x1000);
        put32(&mut img, 0x11c, 0);
        put32(&mut img, 0x120, 0x21c0); // directory 3 RVA (unmapped before Go; 0x11c0 after Go)
        put32(&mut img, 0x124, 24); // directory 3 size
        let sh = 0x98 + 240;
        put32(&mut img, sh + 8, 0x200);
        put32(&mut img, sh + 12, 0x1000);
        put32(&mut img, sh + 16, 0x200);
        put32(&mut img, sh + 20, 0x200);
        // Exception entries at [0x3c0, 0x3d8) naming records A (0x360) and B (0x380).
        put32(&mut img, 0x3c8, 0x1160);
        put32(&mut img, 0x3d4, 0x1180);
        let rec = [0x08u8, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0];
        img[0x360..0x36c].copy_from_slice(&rec);
        img[0x380..0x38c].copy_from_slice(&rec);

        assert!(pe_layout(&img[..]).is_none(), "pre-Go image must have no PE unwind layout");
        let mut probe = img.clone();
        go_funcs(&mut probe, 0xa0, true);
        assert!(pe_layout(&probe[..]).is_some(), "post-Go image must introduce a PE unwind layout");

        let choice = Choice { filter: PE_UNWIND | GO_FUNCS, go: [0xa0, 0] };
        let mut copy = img.clone();
        assert_eq!(choice.holds(&mut copy, 0, true), Err(Error::TooLarge));
        assert_eq!(copy, img, "holds must restore Go before returning TooLarge");
        assert!(!choice.apart(&mut copy, 0));
        assert_eq!(copy, img, "apart must restore Go before returning false");
        assert_eq!(choice.apply_limited(&mut copy, 0, true, crate::Lim::none(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(copy, img, "apply_limited must leave caller buffer unchanged on refusal");

        // Control 1: ordinary no-layout Go buffer (Go does not introduce a PE layout).
        let mut plain_go = vec![0u8; 0x200];
        plain_go[0x40..0x48].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        put64(&mut plain_go, 0x40 + 8, 1);
        for k in 0..5 {
            put64(&mut plain_go, 0x40 + 32 + 8 * k, 0x48);
        }
        put32(&mut plain_go, 0x88, 0x100);
        put32(&mut plain_go, 0x8c, 16);
        put32(&mut plain_go, 0x90, 0x200);
        put32(&mut plain_go, 0x94, 56);
        let c_plain = Choice { filter: PE_UNWIND | GO_FUNCS, go: [0x40, 0x40] };
        let mut work = plain_go.clone();
        assert!(c_plain.apart(&mut work, 0));
        c_plain.apply_limited(&mut work, 0, true, crate::Lim::none(usize::MAX)).unwrap();
        assert_ne!(work, plain_go);
        c_plain.apply_limited(&mut work, 1, false, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(work, plain_go);

        // Control 2: already-disjoint PE unwind layout + Go table at go >= span.1.
        let mut disjoint = vec![0u8; 0x600];
        disjoint[..0x400].copy_from_slice(&img);
        // Clear overlapping Go header at 0xa0 and restore valid PE dir 3 at 0x120 -> [0x3c0, 0x3d8).
        disjoint[0xa0..0x104].fill(0);
        disjoint[0x118..0x120].fill(0);
        put32(&mut disjoint, 0x120, 0x11c0);
        put32(&mut disjoint, 0x124, 24);
        // Place Go header at 0x400 >= span.1 (0x3d8).
        disjoint[0x400..0x408].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        put64(&mut disjoint, 0x400 + 8, 1);
        for k in 0..5 {
            put64(&mut disjoint, 0x400 + 32 + 8 * k, 0x48);
        }
        put32(&mut disjoint, 0x448, 0x100);
        put32(&mut disjoint, 0x44c, 16);
        put32(&mut disjoint, 0x450, 0x200);
        put32(&mut disjoint, 0x454, 56);
        let c_disjoint = Choice { filter: PE_UNWIND | GO_FUNCS, go: [0x400, 0x400] };
        let mut work = disjoint.clone();
        assert!(pe_layout(&work[..]).is_some_and(|l| l.span.1 <= 0x400));
        assert!(c_disjoint.apart(&mut work, 0));
        c_disjoint.apply_limited(&mut work, 0, true, crate::Lim::none(usize::MAX)).unwrap();
        assert_ne!(work, disjoint);
        c_disjoint.apply_limited(&mut work, 1, false, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(work, disjoint);
    }

    /// On `ELF_TABLES | GO_FUNCS`, when `go_funcs` turns an initially absent `.eh_frame_hdr`
    /// into a valid unwind layout, both `filter_base` and `apply_limited` must measure scratch
    /// against the post-Go layout, refuse when `max_memory` is too small, and roll back Go so
    /// caller bytes are unchanged.
    #[test]
    fn pre_table_go_charges_post_pre_scratch_and_rolls_back_on_refusal() {
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

        let mut img = vec![0u8; 0x20400];
        img[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        put64(&mut img, 0x28, 0x200); // shoff
        put16(&mut img, 0x3a, 0x40); // shentsize
        put16(&mut img, 0x3c, 4); // shnum
        put16(&mut img, 0x3e, 1); // shstrndx

        // Section 1: .shstrtab at [0x300, 0x340)
        put32(&mut img, 0x240 + 4, 3);
        put64(&mut img, 0x240 + 0x18, 0x300);
        put64(&mut img, 0x240 + 0x20, 0x40);
        img[0x300..0x319].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");

        // Section 2: .eh_frame_hdr at [0x120, 0x160)
        put32(&mut img, 0x280, 1);
        put32(&mut img, 0x280 + 4, 1);
        put64(&mut img, 0x280 + 0x10, 0x1000);
        put64(&mut img, 0x280 + 0x18, 0x120);
        put64(&mut img, 0x280 + 0x20, 0x40);

        // Section 3: .eh_frame at [0x400, 0x20400) (128 KiB -> unwind_scratch >= 768 KiB)
        put32(&mut img, 0x2c0, 15);
        put32(&mut img, 0x2c0 + 4, 1);
        put64(&mut img, 0x2c0 + 0x10, 0x2000);
        put64(&mut img, 0x2c0 + 0x18, 0x400);
        put64(&mut img, 0x2c0 + 0x20, 0x20000);

        // Go header at 0x60 with functab at 0x118; entry 1 at 0x120 steps into [1, 0x1b, 0x03, 0x3b].
        img[0x60..0x68].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        put64(&mut img, 0x60 + 8, 1);
        for k in 0..5 {
            put64(&mut img, 0x60 + 32 + 8 * k, 0xb8);
        }
        put32(&mut img, 0x118, 0x1000_0000);
        put32(&mut img, 0x120, u32::from_le_bytes([1, 0x1b, 0x03, 0x3b]).wrapping_add(0x1000_0000));

        assert!(unwind_tables(&img[..]).is_none(), "pre-Go image must have no ELF unwind tables");
        let mut probe = img.clone();
        go_funcs(&mut probe, 0x60, true);
        let post = unwind_tables(&probe[..]).expect("post-Go image must expose ELF unwind tables");
        assert!(unwind_scratch(post) >= 6 * 0x20000);

        let choice = Choice { filter: ELF_TABLES | GO_FUNCS, go: [0x60, 0x60] };
        let small = crate::sync::Budget::new(64 * 1024);
        let small_mem = crate::sync::Mem::root(&small);
        let mut copy = img.clone();
        assert_eq!(choice.filter_base(&mut copy, small_mem.lim(usize::MAX), true).map(|_| ()), Err(Error::TooLarge));
        assert_eq!(copy, img, "filter_base must roll back Go on post-pre scratch refusal");
        assert_eq!(choice.apply_limited(&mut copy, 0, true, small_mem.lim(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(copy, img, "apply_limited must roll back Go on post-pre scratch refusal");

        let large = crate::sync::Budget::new(2 * 1024 * 1024);
        let large_mem = crate::sync::Mem::root(&large);
        let mut work = img.clone();
        let held = choice.filter_base(&mut work, large_mem.lim(usize::MAX), true).unwrap();
        assert_ne!(work, img);
        drop(held);
        choice.apply_held(&mut work, 0, false);
        assert_eq!(work, img);
    }

    #[test]
    fn elf_tables_rela_and_arm64_charge_post_pre_scratch() {
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

        // Part A (R29 F1): plain Filter 11 (ELF_TABLES) where SHT_RELA overlaps .eh_frame_hdr
        // and introduces the [1, 0x1b, 0x03, 0x3b] header magic only after forward rela.
        let mut img = vec![0u8; 0x20400];
        img[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        put64(&mut img, 0x28, 0x200);
        put16(&mut img, 0x3a, 0x40);
        put16(&mut img, 0x3c, 5);
        put16(&mut img, 0x3e, 1);
        // Sec 1: .shstrtab at [0x340, 0x380)
        put32(&mut img, 0x240 + 4, 3);
        put64(&mut img, 0x240 + 0x18, 0x340);
        put64(&mut img, 0x240 + 0x20, 0x40);
        img[0x340..0x359].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");
        // Sec 2: .eh_frame_hdr at [0x100, 0x140)
        put32(&mut img, 0x280, 1);
        put32(&mut img, 0x280 + 4, 1);
        put64(&mut img, 0x280 + 0x10, 0x1000);
        put64(&mut img, 0x280 + 0x18, 0x100);
        put64(&mut img, 0x280 + 0x20, 0x40);
        // Sec 3: .eh_frame at [0x400, 0x20400) (128 KiB -> unwind_scratch >= 768 KiB)
        put32(&mut img, 0x2c0, 15);
        put32(&mut img, 0x2c0 + 4, 1);
        put64(&mut img, 0x2c0 + 0x10, 0x2000);
        put64(&mut img, 0x2c0 + 0x18, 0x400);
        put64(&mut img, 0x2c0 + 0x20, 0x20000);
        // Sec 4: SHT_RELA at [0xe8, 0x118) (2 entries of 24 B; entry 1 r_offset sits at 0x100)
        put32(&mut img, 0x300 + 4, 4);
        put64(&mut img, 0x300 + 0x18, 0xe8);
        put64(&mut img, 0x300 + 0x20, 48);
        put64(&mut img, 0x300 + 0x38, 24);
        put64(&mut img, 0xe8, 1);
        put64(&mut img, 0x100, u64::from(u32::from_le_bytes([1, 0x1b, 0x03, 0x3b])) + 1);

        assert!(unwind_tables(&img[..]).is_none(), "pre-rela image must have no ELF unwind tables");
        let mut probe = img.clone();
        rela(&mut probe, true);
        let post = unwind_tables(&probe[..]).expect("post-rela image must expose ELF unwind tables");
        assert!(unwind_scratch(post) >= 6 * 0x20000);

        let f11 = Choice { filter: ELF_TABLES, go: [0; 2] };
        let small = crate::sync::Budget::new(64 * 1024);
        let small_mem = crate::sync::Mem::root(&small);
        let mut copy = img.clone();
        assert_eq!(f11.filter_base(&mut copy, small_mem.lim(usize::MAX), true).map(|_| ()), Err(Error::TooLarge));
        assert_eq!(copy, img, "filter_base must roll back rela on post-rela scratch refusal");
        assert_eq!(f11.apply_limited(&mut copy, 0, true, small_mem.lim(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(copy, img, "apply_limited must roll back rela on post-rela scratch refusal");

        let large = crate::sync::Budget::new(2 * 1024 * 1024);
        let large_mem = crate::sync::Mem::root(&large);
        let mut work = img.clone();
        let held = f11.filter_base(&mut work, large_mem.lim(usize::MAX), true).unwrap();
        assert_ne!(work, img);
        drop(held);
        f11.apply_held(&mut work, 0, false);
        assert_eq!(work, img);
        f11.apply_limited(&mut work, 0, true, large_mem.lim(usize::MAX)).unwrap();
        assert_ne!(work, img);
        f11.apply_limited(&mut work, 0, false, large_mem.lim(usize::MAX)).unwrap();
        assert_eq!(work, img);

        // Part B (R29 F2): Filter 139 (ELF_TABLES | ARM64_CODE) inverse where an aligned BL word
        // at the end of ".eh_frame_hdr\0" in .shstrtab is hidden until arm64(false) runs.
        let mut plain = vec![0u8; 0x20400];
        plain[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        put16(&mut plain, 0x12, 183); // EM_AARCH64
        put64(&mut plain, 0x20, 0x40); // phoff
        put64(&mut plain, 0x28, 0x200); // shoff
        put16(&mut plain, 0x36, 56); // phentsize
        put16(&mut plain, 0x38, 1); // phnum
        put16(&mut plain, 0x3a, 0x40); // shentsize
        put16(&mut plain, 0x3c, 4); // shnum
        put16(&mut plain, 0x3e, 1); // shstrndx
        // PT_LOAD PF_X covering [0x80, 0x20400)
        put32(&mut plain, 0x40, 1);
        put32(&mut plain, 0x40 + 4, 1);
        put64(&mut plain, 0x40 + 8, 0x80);
        put64(&mut plain, 0x40 + 0x20, 0x20380);
        // Sec 1: .shstrtab at [0x300, 0x340); ".eh_frame_hdr\0" at 0x301..0x30f, 0x94 at 0x30f
        // makes aligned word 0x30c..0x310 = [b'd', b'r', 0, 0x94] (BL opcode).
        put32(&mut plain, 0x240 + 4, 3);
        put64(&mut plain, 0x240 + 0x18, 0x300);
        put64(&mut plain, 0x240 + 0x20, 0x40);
        plain[0x301..0x30f].copy_from_slice(b".eh_frame_hdr\0");
        plain[0x30f] = 0x94;
        plain[0x320..0x32a].copy_from_slice(b".eh_frame\0");
        // Sec 2: .eh_frame_hdr at [0x100, 0x140)
        put32(&mut plain, 0x280, 1);
        put32(&mut plain, 0x280 + 4, 1);
        put64(&mut plain, 0x280 + 0x10, 0x1000);
        put64(&mut plain, 0x280 + 0x18, 0x100);
        put64(&mut plain, 0x280 + 0x20, 0x40);
        plain[0x100..0x104].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);
        // Sec 3: .eh_frame at [0x400, 0x20400) (128 KiB -> unwind_scratch >= 768 KiB)
        put32(&mut plain, 0x2c0, 0x20);
        put32(&mut plain, 0x2c0 + 4, 1);
        put64(&mut plain, 0x2c0 + 0x10, 0x2000);
        put64(&mut plain, 0x2c0 + 0x18, 0x400);
        put64(&mut plain, 0x2c0 + 0x20, 0x20000);

        let f139 = Choice { filter: ELF_TABLES | ARM64_CODE, go: [0; 2] };
        let mut filtered = plain.clone();
        f139.apply(&mut filtered, 1, true);
        assert!(unwind_tables(&filtered[..]).is_none(), "forward ARM64 must hide .eh_frame_hdr name");
        let mut copy = filtered.clone();
        assert_eq!(f139.apply_limited(&mut copy, 1, false, small_mem.lim(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(copy, filtered, "apply_limited inverse must roll back arm64 on post-arm64 refusal");
        f139.apply_limited(&mut copy, 1, false, large_mem.lim(usize::MAX)).unwrap();
        assert_eq!(copy, plain);
    }

    /// Runs `f` with [`TEST_FRAME_CAP`] set to `cap`, restoring the previous cap on return or panic.
    #[cfg(feature = "std")]
    fn with_frame_cap<R>(cap: usize, f: impl FnOnce() -> R) -> R {
        struct Reset(usize);
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_FRAME_CAP.with(|c| c.set(self.0));
            }
        }
        let prev = TEST_FRAME_CAP.with(|c| c.replace(cap));
        let _reset = Reset(prev);
        f()
    }

    /// Council R30 Sol F1 & R31 Opus B1 / Sol B2: mutable encoding (`encode_with_mut`) must run
    /// post-pre-pass `filter_in_place` preflight on both sides, rolling back pre passes and any
    /// already-filtered side before falling back to the plain delta, matching `encode_with`.
    #[test]
    fn encode_with_mut_refusal_restores_both_sides_and_falls_back() {
        // Part A: PE_UNWIND pair where one side is apart and the other has shared FuncInfos.
        // Both directions select PE_UNWIND; refusing on side 1 must restore the already-filtered
        // side 0, and refusing on side 0 must leave both buffers untouched.
        let apart = pe_shared_maps(64, 64, false);
        let shared = pe_shared_maps(64, 64, true);
        let opts = crate::Options::default().threads(1);
        assert_eq!(choice(&apart, &shared, opts.level, false), Some(Choice { filter: PE_UNWIND, go: [0; 2] }));
        assert_eq!(choice(&shared, &apart, opts.level, false), Some(Choice { filter: PE_UNWIND, go: [0; 2] }));

        for (lhs, rhs, label) in [(&apart, &shared, "side 1 refusal"), (&shared, &apart, "side 0 refusal")] {
            let expected = crate::encode_with(lhs, rhs, opts);
            let mut b = lhs.clone();
            let mut n = rhs.clone();
            let got = crate::encode_with_mut(&mut b, &mut n, opts);
            assert_eq!(b, *lhs, "{label}: base must be restored");
            assert_eq!(n, *rhs, "{label}: new must be restored");
            assert_eq!(got, expected, "{label}: mutable and immutable fallback deltas must match");
            assert_eq!(crate::decode(lhs, &got).unwrap(), *rhs, "{label}: fallback delta must decode");
        }

        // Part B: side 1 `filter_in_place` and `apply_limited` on `ELF_TABLES | (ADDENDS << 1)`
        // (Filter 75) where both `addends` and `rela` mutate bytes and `rela` reveals `.eh_frame_hdr`
        // before `scratch`/`holds` check the post-rela unwind tables.
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

        let mut img = vec![0u8; 0x20400];
        img[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        put16(&mut img, 0x12, 62); // EM_X86_64
        put64(&mut img, 0x28, 0x200);
        put16(&mut img, 0x3a, 0x40);
        put16(&mut img, 0x3c, 6);
        put16(&mut img, 0x3e, 1);
        // Sec 1: .shstrtab at [0x380, 0x3c0)
        put32(&mut img, 0x240 + 4, 3);
        put64(&mut img, 0x240 + 0x18, 0x380);
        put64(&mut img, 0x240 + 0x20, 0x40);
        img[0x380..0x399].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");
        // Sec 2: .eh_frame_hdr at [0x100, 0x140)
        put32(&mut img, 0x280, 1);
        put32(&mut img, 0x280 + 4, 1);
        put64(&mut img, 0x280 + 0x10, 0x1000);
        put64(&mut img, 0x280 + 0x18, 0x100);
        put64(&mut img, 0x280 + 0x20, 0x40);
        // Sec 3: .eh_frame at [0x400, 0x20400)
        put32(&mut img, 0x2c0, 15);
        put32(&mut img, 0x2c0 + 4, 1);
        put64(&mut img, 0x2c0 + 0x10, 0x2000);
        put64(&mut img, 0x2c0 + 0x18, 0x400);
        put64(&mut img, 0x2c0 + 0x20, 0x20000);
        // Sec 4: SHT_RELA at [0xe8, 0x118): entry 0 is R_X86_64_RELATIVE (type 8) targeting
        // writable Sec 5 word at 0x3c0; entry 1 r_offset sits at 0x100 and reveals .eh_frame_hdr.
        put32(&mut img, 0x300 + 4, 4);
        put64(&mut img, 0x300 + 0x18, 0xe8);
        put64(&mut img, 0x300 + 0x20, 48);
        put64(&mut img, 0x300 + 0x38, 24);
        put64(&mut img, 0xe8, 0x3000);
        put64(&mut img, 0xf0, 8); // R_X86_64_RELATIVE
        put64(&mut img, 0xf8, 0x1234_5678);
        put64(&mut img, 0x100, u64::from(u32::from_le_bytes([1, 0x1b, 0x03, 0x3b])) + 0x3000);
        // Sec 5: writable SHT_PROGBITS at [0x3c0, 0x3d0), addr 0x3000, holding addend 0x1234_5678.
        put32(&mut img, 0x340 + 4, 1);
        put64(&mut img, 0x340 + 8, 1); // SHF_WRITE
        put64(&mut img, 0x340 + 0x10, 0x3000);
        put64(&mut img, 0x340 + 0x18, 0x3c0);
        put64(&mut img, 0x340 + 0x20, 0x10);
        put64(&mut img, 0x3c0, 0x1234_5678);

        let f75 = Choice { filter: ELF_TABLES | (ADDENDS << 1), go: [0; 2] };
        let mut probe_add = img.clone();
        addends(&mut probe_add, true);
        assert_eq!(u64::from_le_bytes(probe_add[0x3c0..0x3c8].try_into().unwrap()), 0, "addends must mutate word");
        let small = crate::sync::Budget::new(64 * 1024);
        let small_mem = crate::sync::Mem::root(&small);
        let mut copy = img.clone();
        assert_eq!(f75.apply_limited(&mut copy, 1, true, small_mem.lim(usize::MAX)), Err(Error::TooLarge));
        assert_eq!(copy, img, "side 1 apply_limited must roll back both rela and addends on refusal");

        // Directly exercise `filter_in_place`'s `pre && holds.is_err()` rollback branch and
        // `filtered` parity when `holds` refuses the post-RELA 128 KiB `.eh_frame`.
        #[cfg(feature = "std")]
        with_frame_cap(64 * 1024, || {
            let mut work = img.clone();
            assert!(!f75.filter_in_place(&mut work, 1), "filter_in_place must refuse post-RELA overflow");
            assert_eq!(work, img, "filter_in_place must roll back both rela and addends on refusal");
            assert!(f75.filtered(&img, 1).is_none(), "filtered must refuse identically to filter_in_place");
        });

        let mut work = img.clone();
        assert!(f75.filter_in_place(&mut work, 1));
        assert_eq!(f75.filtered(&img, 1).as_deref(), Some(work.as_slice()));
        f75.apply_held(&mut work, 1, false);
        assert_eq!(work, img);
    }

    /// Council R31 Opus B1 / Sol B2: end-to-end `encode_with_mut` vs `encode_with` on an
    /// `ELF_TABLES | ADDENDS | (ADDENDS << 1)` pair where one side fits [`TEST_FRAME_CAP`] and
    /// the other exceeds it, verifying pre-pass rollback, side-0 restoration, and plain fallback.
    #[cfg(feature = "std")]
    #[test]
    fn encode_with_mut_elf_capacity_refusal_restores_both_sides_and_falls_back() {
        let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

        let make_elf = |frames_len: usize, seed: u64| {
            let mut e = vec![0u8; 0x1000 + frames_len];
            e[0..6].copy_from_slice(b"\x7fELF\x02\x01");
            put16(&mut e, 0x12, 62); // EM_X86_64
            put64(&mut e, 0x28, 0x100);
            put16(&mut e, 0x3a, 0x40);
            put16(&mut e, 0x3c, 6);
            put16(&mut e, 0x3e, 1);
            // Sec 1: .shstrtab at [0x280, 0x2c0)
            put32(&mut e, 0x140 + 4, 3);
            put64(&mut e, 0x140 + 0x18, 0x280);
            put64(&mut e, 0x140 + 0x20, 0x40);
            e[0x280..0x299].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");
            // Sec 2: SHT_RELA at [0x300, 0x900) — 64 R_X86_64_RELATIVE entries
            put32(&mut e, 0x180 + 4, 4);
            put64(&mut e, 0x180 + 0x18, 0x300);
            put64(&mut e, 0x180 + 0x20, 64 * 24);
            put64(&mut e, 0x180 + 0x38, 24);
            // Sec 3: writable SHT_PROGBITS at [0x900, 0xb00), addr 0x10000
            put32(&mut e, 0x1c0 + 4, 1);
            put64(&mut e, 0x1c0 + 8, 1); // SHF_WRITE
            put64(&mut e, 0x1c0 + 0x10, 0x10000);
            put64(&mut e, 0x1c0 + 0x18, 0x900);
            put64(&mut e, 0x1c0 + 0x20, 64 * 8);
            for k in 0..64usize {
                let addend = seed + 0x1000 * (k as u64 + 1);
                put64(&mut e, 0x300 + 24 * k, 0x10000 + 8 * k as u64);
                put64(&mut e, 0x300 + 24 * k + 8, 8);
                put64(&mut e, 0x300 + 24 * k + 16, addend);
                put64(&mut e, 0x900 + 8 * k, addend);
            }
            // Sec 4: .eh_frame_hdr at [0xb00, 0xd0c) — 64 entries
            put32(&mut e, 0x200, 1);
            put32(&mut e, 0x200 + 4, 1);
            put64(&mut e, 0x200 + 0x10, 0x20000);
            put64(&mut e, 0x200 + 0x18, 0xb00);
            put64(&mut e, 0x200 + 0x20, 12 + 64 * 8);
            e[0xb00..0xb04].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);
            put32(&mut e, 0xb08, 64);
            for k in 0..64u32 {
                put32(&mut e, 0xb0c + 8 * k as usize, 0x1000 + 0x20 * k);
                put32(&mut e, 0xb0c + 8 * k as usize + 4, 0x10000);
            }
            // Sec 5: .eh_frame at [0x1000, 0x1000 + frames_len)
            put32(&mut e, 0x240, 15);
            put32(&mut e, 0x240 + 4, 1);
            put64(&mut e, 0x240 + 0x10, 0x30000);
            put64(&mut e, 0x240 + 0x18, 0x1000);
            put64(&mut e, 0x240 + 0x20, frames_len as u64);
            e
        };
        let elf_ok = make_elf(0x1000, 0x1111_0000);
        let elf_big = make_elf(0x20000, 0x2222_0000);
        let opts = crate::Options::default().threads(1);
        let expected_choice = Some(Choice { filter: ELF_TABLES | ADDENDS | (ADDENDS << 1), go: [0; 2] });
        assert_eq!(choice(&elf_ok, &elf_big, opts.level, false), expected_choice);
        assert_eq!(choice(&elf_big, &elf_ok, opts.level, false), expected_choice);

        with_frame_cap(64 * 1024, || {
            for (lhs, rhs, label) in [(&elf_ok, &elf_big, "ELF side 1 refusal"), (&elf_big, &elf_ok, "ELF side 0 refusal")] {
                let expected = crate::encode_with(lhs, rhs, opts);
                let mut b = lhs.clone();
                let mut n = rhs.clone();
                let got = crate::encode_with_mut(&mut b, &mut n, opts);
                assert_eq!(b, *lhs, "{label}: base must be restored");
                assert_eq!(n, *rhs, "{label}: new must be restored");
                assert_eq!(got, expected, "{label}: mutable and immutable fallback deltas must match");
                assert_ne!(got.first(), Some(&FILTER_BYTE), "{label}: refused pair must fall back to plain delta");
                assert_eq!(crate::decode(lhs, &got).unwrap(), *rhs, "{label}: fallback delta must decode");
            }
        });
    }
}
