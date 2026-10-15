//! Filtered deltas: ARM64 branch and ADRP targets made absolute before diffing.
//!
//! In ARM64 code, a BL instruction holds the distance to its target in words and an ADRP the
//! distance to its target's page. When code moves, every call across the move changes, and a
//! moved function's calls no longer match their old bytes, so the parse breaks its copies at
//! each of them. Rewriting the fields as absolute targets (as xz's ARM64 filter does) makes
//! the calls of a moved function match again, at the price of calls whose callee moved while
//! they did not. The encoder of the higher levels codes both ways and keeps the smaller. The
//! decoder applies the filter to the base, decodes the inner delta against it and undoes the
//! filter on the result.

use crate::Error;

/// First byte of a filtered delta; the filter, then an ordinary delta follow.
pub(crate) const FILTER_BYTE: u8 = 0x44;
/// The ARM64 filter.
pub(crate) const ARM64: u64 = 1;

const PAGE_BITS: u32 = 12;

fn u16_at(data: &[u8], i: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(*data.get(i..)?.first_chunk()?)))
}

fn u32_at(data: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*data.get(i..)?.first_chunk()?))
}

fn u64_at(data: &[u8], i: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(*data.get(i..)?.first_chunk()?)).ok()
}

/// The executable file ranges of an `AArch64` ELF or ARM64 Mach-O image, after its headers
/// (which the filter must leave as they are: the decoder reads them from its output).
fn code_ranges(data: &[u8]) -> Vec<(usize, usize)> {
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

/// Whether the filter may help `base` and `new`: both ARM64 code.
pub(crate) fn applies(base: &[u8], new: &[u8]) -> bool {
    crate::approx::is_arm64(base) && crate::approx::is_arm64(new)
}

/// `data` with the ARM64 filter applied.
pub(crate) fn filtered(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    arm64(&mut out, true);
    out
}

/// The filter of a filtered delta and the inner delta after it.
pub(crate) fn split(delta: &[u8]) -> Result<&[u8], Error> {
    let (filter, used) = crate::read_varint(delta)?;
    if filter != ARM64 {
        return Err(Error::Corrupt);
    }
    Ok(&delta[used..])
}
