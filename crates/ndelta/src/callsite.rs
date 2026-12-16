//! The call-site tables of an executable's exception records (LSDAs: ELF `.gcc_except_table`,
//! Mach-O `__gcc_except_tab`), coded against the base's apart from the rest of the delta
//! ([`CALL_SITES`]).
//!
//! A function's LSDA lists its call sites (start, length and landing pad as offsets in the
//! function, and an action) as unsigned LEB128 numbers. When a function's code changes, every
//! offset after the change moves, so its whole table differs, and the ordinary delta codes it
//! as new bytes (a few percent of the delta of a Rust or C++ program). Here the records that
//! appear nowhere in the base (byte for byte) are taken out of the new data (their tables
//! zeroed there) into one stream of their rows, each row's start as the gap after the row
//! before, its landing pad as the step from the last one: rows that only moved read the same.
//! That stream is coded against the same stream of all the base's records, which the decoder
//! builds from the base, and the decoder writes the rows back into the tables after the rest
//! of the delta is decoded. Only records whose numbers are written in their shortest form are
//! taken, so that writing them back gives the same bytes.

use crate::prelude::*;

use crate::Error;
use crate::filter::{cie_encodings, elf_headers, elf_section, u32_at, uleb};

/// The filter number of the layer: `0x20`, varint 14, the varint length of the rows' delta,
/// that delta, then the delta of the new data with the taken tables zeroed. The rows' delta
/// gives the varint count of the records taken, the varint gaps between their indices among the
/// new data's tables, then their rows.
pub(crate) const CALL_SITES: u64 = 14;

/// The layer's plan ([`plan`]): the base's rows, the taken records' indices and rows, and their
/// tables.
pub(crate) type Plan = (Vec<u8>, Vec<u8>, Vec<(usize, usize)>);

/// A section's file range and address (low 32 bits).
type Section = (usize, usize, u32);

/// The file ranges of the call-site tables of an image's LSDAs, in file order and apart: in a
/// little-endian ELF64 file, LSDAs named by the FDEs of `.eh_frame` in `.gcc_except_table`; in a
/// thin 64-bit Mach-O image, those named by `__unwind_info`'s LSDA index and by `__eh_frame`'s
/// FDEs in `__gcc_except_tab`. An LSDA must have no landing-pad base, a call-site encoding of
/// `01` (ULEB128) and its table within the section. The tables are found through headers,
/// never read from the tables themselves.
#[allow(clippy::cast_possible_truncation)]
///
/// Taken from `lim` while they are found, the CIEs (16 bytes for each of 17 bytes or more,
/// growing) and LSDAs at most three bytes a byte of the frames; given back but the tables' own
/// memory, which the hold returned keeps.
pub(crate) fn tables<'a>(data: &[u8], lim: crate::Lim<'a>) -> Result<(Vec<(usize, usize)>, crate::sync::Hold<'a>), Error> {
    let (frames, macho, except, mem) = if let Some((frames, except)) = sections(data) {
        (Some(frames), None, except, (frames.1 - frames.0).saturating_mul(3))
    } else if let Some(m) = crate::filter::macho_unwind_tables(data)
        && let Some((start, end, addr)) = m.except
    {
        let mem = (m.info.1 - m.info.0)
            .saturating_mul(4)
            .saturating_add(m.frames.map_or(0, |(s, e, _)| (e - s).saturating_mul(3)));
        (m.frames.map(|(s, e, a)| (s, e, a as u32)), Some(m), (start, end, addr as u32), mem)
    } else {
        return Ok((Vec::new(), lim.take(0)?));
    };
    let held = lim.take(mem)?;
    let mut lsdas: Vec<usize> = Vec::new();
    if let Some(m) = macho {
        let info = &data[m.info.0..m.info.1];
        // The LSDA index: (function, LSDA) offsets from the image base, from the first-level
        // index's first entry's offset to its last's (the end marker).
        if let Some((first, last)) = crate::filter::info_index(info)
            .and_then(|(s, e)| Some((u32_at(info, s + 8)? as usize, u32_at(info, e.checked_sub(4)?)? as usize)))
        {
            for at in (first..last.min(info.len())).step_by(8) {
                let Some(offset) = u32_at(info, at + 4) else { break };
                let lsda = (m.base as u32).wrapping_add(offset).wrapping_sub(except.2) as usize;
                if lsda < except.1 - except.0 {
                    #[allow(clippy::disallowed_methods)] // one a record of the unwind info, 8 bytes at least
                    lsdas.push(except.0 + lsda);
                }
            }
        }
    }
    if let Some(frames) = frames {
        frame_lsdas(data, frames, except, &mut lsdas);
    }
    crate::sort_indices(&mut lsdas);
    lsdas.dedup();
    #[allow(clippy::disallowed_methods)] // one a table start found, and at most one a 4 bytes of the table
    let mut out = Vec::with_capacity(lsdas.len().min((except.1 - except.0) / 4));
    let mut last = 0;
    for &lsda in &lsdas {
        // A record must start after the last table taken: zeroed, that table would change
        // the headers read here.
        if let Some((start, end)) = table(&data[..except.1], lsda).filter(|_| lsda >= last) {
            #[allow(clippy::disallowed_methods)] // within its room (made below what it takes)
            out.push((start, end));
            last = end;
        }
    }
    drop(lsdas);
    held.give(mem.saturating_sub(out.capacity() * size_of::<(usize, usize)>()));
    Ok((out, held))
}

/// The LSDAs (file offsets, in `except`) that the FDEs of the `.eh_frame`-format section
/// `frames` name, pushed to `lsdas`; sections as file range and address (low 32 bits). The
/// FDEs' pointers may be absolute or PC-relative, of 4 or 8 bytes ([`pointer`]).
#[allow(clippy::cast_possible_truncation)]
fn frame_lsdas(data: &[u8], (frames, frames_end, frames_addr): Section, (except, except_end, except_addr): Section, lsdas: &mut Vec<usize>) {
    // Each CIE's code address width and LSDA encoding, if both are supported.
    let mut cies: Vec<(usize, u8, u8)> = Vec::new();
    let mut at = frames;
    while let Some(length) = u32_at(data, at) {
        let Some(end) = usize::try_from(length).ok().and_then(|l| (at + 4).checked_add(l)) else { break };
        if length < 4 || length == u32::MAX || end > frames_end {
            break;
        }
        let (record, id_at) = (at, at + 4);
        at = end;
        let Some(id) = u32_at(data, id_at) else { break };
        if id == 0 {
            if let Some((width, lsda)) = cie_encodings(&data[id_at + 4..end])
                .and_then(|(code, lsda)| Some((pointer(code)?.0 as u8, lsda.filter(|&l| pointer(l).is_some())?)))
            {
                #[allow(clippy::disallowed_methods)] // one a frame record of 8 bytes at least
                cies.push((record, width, lsda));
            }
            continue;
        }
        let Some(c) = id_at.checked_sub(id as usize).and_then(|c| cies.binary_search_by_key(&c, |c| c.0).ok()) else {
            continue;
        };
        let (_, width, encoding) = cies[c];
        let Some((size, field)) = uleb(&data[..end], record + 8 + 2 * usize::from(width)) else { continue };
        let Some((_, relative)) = pointer(encoding).filter(|p| size as usize >= p.0 && field + p.0 <= end) else {
            continue;
        };
        // The low 32 bits of the pointer, as of the sections' addresses.
        let v = u32_at(data, field).unwrap_or(0);
        let base = if relative { frames_addr.wrapping_add((field - frames) as u32) } else { 0 };
        let lsda = base.wrapping_add(v).wrapping_sub(except_addr) as usize;
        if lsda < except_end - except {
            #[allow(clippy::disallowed_methods)] // one a frame record of 8 bytes at least
            lsdas.push(except + lsda);
        }
    }
}

/// The width of a pointer of DWARF encoding `encoding` and whether it is PC-relative: absolute
/// or PC-relative, 4 bytes (`03`, `0B`) or 8 (`00`, `04`, `0C`); others are not supported.
const fn pointer(encoding: u8) -> Option<(usize, bool)> {
    let width = match encoding & 0xf {
        3 | 0xb => 4,
        0 | 4 | 0xc => 8,
        _ => return None,
    };
    match encoding & 0x70 {
        0 => Some((width, false)),
        0x10 => Some((width, true)),
        _ => None,
    }
}

/// The `.eh_frame` and `.gcc_except_table` sections of a little-endian ELF64 file: file range
/// and address (low 32 bits) of each, apart from the ELF header (`0..0x40`), each other, the
/// section headers and their names.
fn sections(data: &[u8]) -> Option<(Section, Section)> {
    let (sections, names, headers) = elf_headers(data)?;
    let frames = elf_section(data, sections, names, b".eh_frame\0")?;
    let except = elf_section(data, sections, names, b".gcc_except_table\0")?;
    let apart = |a: (usize, usize), b: (usize, usize)| a.1 <= b.0 || b.1 <= a.0;
    let fixed = [headers, names, (0, 0x40)];
    let tables = [(frames.0, frames.1), (except.0, except.1)];
    (apart(tables[0], tables[1]) && tables.iter().all(|&t| fixed.iter().all(|&f| apart(t, f)))).then_some((frames, except))
}

/// The call-site table of the LSDA at `at` in `data` (which ends with its section): `FF` (no
/// landing-pad base), a type-table encoding (then, unless `FF`, a ULEB128 offset), `01` and the
/// table's ULEB128 length.
fn table(data: &[u8], at: usize) -> Option<(usize, usize)> {
    let (&[lpstart, types], _) = data.get(at..)?.split_first_chunk::<2>()?;
    let mut q = at + 2;
    if types != 0xff {
        q = uleb(data, q)?.1;
    }
    if lpstart != 0xff || *data.get(q)? != 1 {
        return None;
    }
    let (len, start) = uleb(data, q + 1)?;
    let end = start.checked_add(len as usize).filter(|&e| e <= data.len())?;
    Some((start, end))
}

/// The rows of the call-site table `table` as [`CALL_SITES`] streams them (16 bytes a row: the
/// start's gap after the row before, the length, the landing pad ([`pad_step`]), the action;
/// u32 each) appended to `out`, if the table is whole rows of numbers in their shortest form.
fn rows(table: &[u8], out: &mut Vec<u8>) -> bool {
    let mark = out.len();
    let (mut at, mut end, mut pad) = (0, 0u32, 0u32);
    while at < table.len() {
        let mut row = [0u32; 4];
        for v in &mut row {
            // Shortest form, and no bits past 32 (which the reader drops).
            let Some((value, next)) = uleb(table, at).filter(|&(v, n)| n - at == uleb_len(v) && (n - at < 5 || table[n - 1] < 0x10)) else {
                out.truncate(mark);
                return false;
            };
            (*v, at) = (value, next);
        }
        let coded = [row[0].wrapping_sub(end), row[1], pad_step(row[2], pad), row[3]];
        out.extend(coded.iter().flat_map(|v| v.to_le_bytes()));
        end = row[0].wrapping_add(row[1]);
        pad = if row[2] == 0 { pad } else { row[2] };
    }
    true
}

/// A landing pad `landing` as coded after the last nonzero one `pad`: 0 for none, else its step
/// from `pad`, a step of 0 as `-pad` (which no other step can be: it would be a pad of 0).
const fn pad_step(landing: u32, pad: u32) -> u32 {
    match landing.wrapping_sub(pad) {
        _ if landing == 0 => 0,
        0 => pad.wrapping_neg(),
        step => step,
    }
}

/// [`pad_step`] undone.
const fn pad_of(coded: u32, pad: u32) -> u32 {
    if coded == 0 {
        0
    } else if coded == pad.wrapping_neg() {
        pad
    } else {
        pad.wrapping_add(coded)
    }
}

/// The length of `v` in ULEB128's shortest form.
const fn uleb_len(v: u32) -> usize {
    (32 - (v | 1).leading_zeros() as usize).div_ceil(7)
}

/// [`rows_within`], none where too large (the made-bases tests').
#[cfg(all(test, feature = "std", feature = "containers"))]
pub(crate) fn all_rows(data: &[u8]) -> Vec<u8> {
    rows_within(data).unwrap_or_default()
}

/// The rows of every call-site table of `data` ([`tables`], [`rows`]): the stream the new
/// data's taken records are coded against; too large where its room cannot be had.
fn rows_within(data: &[u8]) -> Result<Vec<u8>, Error> {
    all_rows_of(data, &tables(data, crate::Lim::none(usize::MAX)).map(|t| t.0).unwrap_or_default())
}

/// [`rows_within`] of the tables `found` in `data`: room made for 16 bytes a row of 4 bytes at
/// least ([`rows_memory`]), or too large where it cannot be had.
fn all_rows_of(data: &[u8], found: &[(usize, usize)]) -> Result<Vec<u8>, Error> {
    let mut out = crate::room(rows_memory(found))?;
    for &(start, end) in found {
        rows(&data[start..end], &mut out);
    }
    Ok(out)
}

/// The most the rows of the tables `found` take ([`rows`]: 16 bytes for each, of 4 bytes or
/// more), saturating: on 32-bit targets tables of 1 GiB wrapped to nothing past the memory
/// limit, and of 512 MiB asked for more than a `Vec` holds (council round 14, Neon M1).
fn rows_memory(found: &[(usize, usize)]) -> usize {
    // Tables lie within the data, apart: their bytes add up to at most its length.
    found.iter().map(|t| t.1 - t.0).sum::<usize>().saturating_mul(4)
}

/// The layer for `base` and `new`, if any of `new`'s call-site tables appears nowhere in the
/// base and is in shortest form ([`Plan`]).
pub(crate) fn plan(base: &[u8], new: &[u8]) -> Option<Plan> {
    let new_tables = tables(new, crate::Lim::none(usize::MAX)).ok()?.0;
    if new_tables.is_empty() {
        return None;
    }
    let base_tables = tables(base, crate::Lim::none(usize::MAX)).ok()?.0;
    // Inserted one by one: collecting sorts them first, with a sort of its own (code size).
    let mut known = alloc::collections::BTreeSet::new();
    for &(s, e) in &base_tables {
        #[allow(clippy::disallowed_methods)] // encoder: one a call-site table of the base, tables apart and in order
        known.insert(&base[s..e]);
    }
    // The new rows grow by doubling: past half of what a `Vec` holds (32-bit targets) not
    // this layer.
    if rows_memory(&new_tables) > isize::MAX.unsigned_abs() / 2 {
        return None;
    }
    let (mut taken, mut rows_new, mut indices) = (Vec::new(), Vec::new(), Vec::new());
    for (k, &(s, e)) in new_tables.iter().enumerate() {
        if s < e && !known.contains(&new[s..e]) && rows(&new[s..e], &mut rows_new) {
            #[allow(clippy::disallowed_methods)] // encoder: one a table of the new data found
            taken.push((s, e));
            #[allow(clippy::disallowed_methods)] // encoder: one a table of the new data found
            indices.push(k);
        }
    }
    if taken.is_empty() {
        return None;
    }
    let mut side = Vec::new();
    crate::write_varint(&mut side, indices.len() as u64);
    let mut next = 0;
    for k in indices {
        crate::write_varint(&mut side, (k - next) as u64);
        next = k + 1;
    }
    #[allow(clippy::disallowed_methods)] // encoder: the new tables' rows, held
    side.extend_from_slice(&rows_new);
    Some((rows_within(base).ok()?, side, taken))
}

/// The rows' delta of a [`CALL_SITES`] delta (after the filter number) and the inner delta.
pub(crate) fn split(delta: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let (len, used) = crate::read_varint(delta)?;
    let end = usize::try_from(len).ok().and_then(|l| used.checked_add(l)).filter(|&e| e <= delta.len()).ok_or(Error::Truncated)?;
    Ok((&delta[used..end], &delta[end..]))
}

/// Writes the taken records' rows back into the call-site tables of `out` (the inner delta's
/// result): the rows' delta `rows` decoded against the base's rows, each table filled with
/// rows in shortest form to its exact length.
pub(crate) fn fill(out: &mut [u8], base: &[u8], rows: &[u8], lim: crate::Lim<'_>) -> Result<(), Error> {
    crate::core_inner(rows)?;
    // Its archive entries with this layer open, before they decode: nesting through the rows
    // is refused as through the inner delta.
    crate::layers::check_inner(crate::layers::Kind::CallSites, rows)?;
    #[cfg(all(test, feature = "std"))]
    crate::sync::seen_made("call sites", lim);
    // The output's tables, held from when they are made (by the hold `tables` returns, which
    // every later step is taken inside).
    let (found, found_held) = tables(out, lim)?;
    // At least 4 bytes a row in a table: at most 16 bytes of rows for 4 of table, and a varint
    // (up to 10 bytes) for each table and their count.
    let total = found.iter().fold(10usize, |acc, t| acc.saturating_add((t.1 - t.0).saturating_mul(4)).saturating_add(10));
    // The base's tables (taken where a layer made the base; a caller's base's are in `E`), its
    // rows, and the stream decoded against them (charged as it is).
    let (base_tables, base_held) = tables(base, if lim.made() { found_held.lim(0) } else { crate::Lim::none(0) })?;
    let rows_mem = rows_memory(&base_tables);
    let hold = if lim.made() { base_held.lim(0) } else { found_held.lim(0) }.hold(rows_mem)?;
    let base_rows = all_rows_of(base, &base_tables)?;
    drop(base_tables);
    let keep = hold.keeper();
    let stream = crate::decode_one(&base_rows, rows, keep.lim(total))?;
    drop(base_rows);
    hold.give(rows_mem);
    let mut used = 0;
    let mut next = || -> Result<usize, Error> {
        // Rebuilt data, not the delta: any fault in it is corrupt, a varint it cuts short too.
        let (v, n) = crate::read_varint(&stream[used..]).map_err(|_| Error::Corrupt)?;
        used += n;
        usize::try_from(v).map_err(|_| Error::Corrupt)
    };
    // At least one record: encoders write the layer only where it takes a table.
    let count = next()?;
    // Each a table's, in order (any other is corrupt below).
    if count == 0 || count > found.len() {
        return Err(Error::Corrupt);
    }
    let _idx = hold.lim(0).take(count * size_of::<usize>())?;
    #[allow(clippy::disallowed_methods)] // one a table found, held (`count` checked against them)
    let mut indices = Vec::with_capacity(count);
    let mut k = 0usize;
    for _ in 0..count {
        let index = k.checked_add(next()?).ok_or(Error::Corrupt)?;
        #[allow(clippy::disallowed_methods)] // within its room: `count`
        indices.push(index);
        k = index.checked_add(1).ok_or(Error::Corrupt)?;
    }
    let (words, rest) = stream[used..].as_chunks::<4>();
    let mut words = words.iter().map(|w| u32::from_le_bytes(*w));
    for k in indices {
        let &(start, end) = found.get(k).ok_or(Error::Corrupt)?;
        let (mut at, mut last_end, mut pad) = (start, 0u32, 0u32);
        while at < end {
            let mut row = [0u32; 4];
            for v in &mut row {
                *v = words.next().ok_or(Error::Corrupt)?;
            }
            let start_offset = last_end.wrapping_add(row[0]);
            let landing = pad_of(row[2], pad);
            for mut v in [start_offset, row[1], landing, row[3]] {
                loop {
                    let byte = (v & 0x7f) as u8;
                    v >>= 7;
                    *out.get_mut(at).filter(|_| at < end).ok_or(Error::Corrupt)? = byte | if v == 0 { 0 } else { 0x80 };
                    at += 1;
                    if v == 0 {
                        break;
                    }
                }
            }
            last_end = start_offset.wrapping_add(row[1]);
            pad = if landing == 0 { pad } else { landing };
        }
    }
    if words.next().is_some() || !rest.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
pub(crate) mod tests {
    use super::*;

    /// The rows' room saturates: on 32-bit targets 1 GiB of tables wrapped to nothing and
    /// passed the memory limit, with overflow checks it panicked (council round 14, Neon M1).
    #[test]
    fn rows_memory_saturates() {
        assert_eq!(rows_memory(&[(4, 10), (20, 22)]), 32);
        assert_eq!(rows_memory(&[(0, usize::MAX / 4 + 1)]), usize::MAX);
        assert_eq!(rows_memory(&[(0, usize::MAX / 2), (usize::MAX / 2, usize::MAX - 1)]), usize::MAX);
    }

    /// Rows whose room passes what a `Vec` holds are too large (32-bit targets: 512 MiB of
    /// tables asked for 2 GiB, "capacity overflow"; the encoder leaves the layer out). Address
    /// space only.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn rows_past_what_a_vec_holds_are_too_large() {
        let data = alloc::vec![0u8; (1 << 29) + 16];
        assert_eq!(all_rows_of(&data, &[(16, (1 << 29) + 16)]).map(|r| r.len()), Err(Error::TooLarge));
    }

    fn uleb_bytes(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            out.push(byte | if v == 0 { 0 } else { 0x80 });
            if v == 0 {
                break;
            }
        }
    }

    /// The LSDAs of `n` functions of three call sites each; from function `from` on, each
    /// function's code before its call sites is `shift` plus up to 39 bytes longer (so they and
    /// their landing pads move), and every other one has a fourth call site.
    pub(crate) fn lsda_records(n: u32, from: u32, shift: u32) -> Vec<Vec<u8>> {
        let mut lsdas = Vec::new();
        for k in 0..n {
            let extra = if k >= from { shift + k * 13 % 40 } else { 0 };
            let mut table = Vec::new();
            let mut sites = vec![(4 + extra, 8, 0, 0), (20 + extra, 6, 60 + extra, 1), (40 + extra, 12, 70 + extra, 0)];
            if k >= from && k % 2 == 0 {
                sites.insert(1, (14 + extra, 3, 50 + extra, 2));
            }
            for (start, len, pad, action) in sites {
                for v in [start + k % 3, len, pad, action] {
                    uleb_bytes(v, &mut table);
                }
            }
            let mut lsda = vec![0xff, 0xff, 1];
            uleb_bytes(table.len() as u32, &mut lsda);
            lsda.extend_from_slice(&table);
            lsdas.push(lsda);
        }
        lsdas
    }

    /// A little-endian ELF64 file with `n` functions, each with an FDE naming an LSDA of three
    /// call sites in `.gcc_except_table` ([`lsda_records`]).
    pub(crate) fn elf(n: u32, from: u32, shift: u32) -> Vec<u8> {
        let addr = |at: usize| 0x40_0000 + at as u32;
        let frames = 0x40;
        let mut d = vec![0u8; frames];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        // CIE: version 1, "zLR", alignments, return register, augmentation data: LSDA and code
        // pointers 32-bit PC-relative.
        d.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'L', b'R', 0, 1, 0x78, 16, 2, 0x1b, 0x1b, 0, 0, 0, 0, 0]);
        let lsdas = lsda_records(n, from, shift);
        let fdes = d.len();
        let except = fdes + 28 * n as usize + 4;
        let mut offsets = Vec::new();
        let mut at = except;
        for lsda in &lsdas {
            offsets.push(at);
            at += lsda.len().next_multiple_of(4);
        }
        for (k, &offset) in offsets.iter().enumerate() {
            let at = d.len();
            let fields = [24u32, (at + 4 - frames) as u32, (0x1000 + 128 * k as u32).wrapping_sub(addr(at + 8)), 100];
            d.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
            d.push(4);
            d.extend_from_slice(&addr(offset).wrapping_sub(addr(at + 17)).to_le_bytes());
            d.extend_from_slice(&[0; 7]);
        }
        d.extend_from_slice(&[0; 4]);
        for lsda in &lsdas {
            d.extend_from_slice(lsda);
            d.resize(d.len().next_multiple_of(4), 0);
        }
        let names = d.len();
        d.extend_from_slice(b"\0.eh_frame\0.gcc_except_table\0.shstrtab\0");
        let shoff = d.len();
        d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        d[0x3a..0x40].copy_from_slice(&[0x40, 0, 4, 0, 3, 0]);
        d.extend_from_slice(&[0u8; 0x40]);
        for (name, start, end, kind) in [(1u32, frames, except, 1u32), (11, except, names, 1), (30, names, shoff, 3)] {
            let mut header = [0u8; 0x40];
            header[..8].copy_from_slice(&[name.to_le_bytes(), kind.to_le_bytes()].concat());
            let fields = [u64::from(addr(start)), start as u64, (end - start) as u64];
            header[0x10..0x28].copy_from_slice(&fields.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
            d.extend_from_slice(&header);
        }
        d
    }

    /// The LSDAs of `elf`'s functions in a thin x86-64 Mach-O image instead: `__TEXT` (base
    /// address `0x1_0000_0000`, file offsets as addresses) with `__unwind_info` (version 1, a
    /// first-level index of one entry and the end marker, an LSDA index of every function) and
    /// `__gcc_except_tab`.
    pub(crate) fn macho(n: u32, from: u32, shift: u32) -> Vec<u8> {
        let lsdas = lsda_records(n, from, shift);
        let (commands, info) = (72 + 2 * 80usize, 0x200);
        let index = 28;
        let lsda_at = index + 24;
        let except = (info + lsda_at + 8 * n as usize).next_multiple_of(16);
        let mut d = vec![0u8; except];
        d[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1]);
        d[16..24].copy_from_slice(&[1, 0, 0, 0, commands as u8, 0, 0, 0]);
        let mut offsets = Vec::new();
        for lsda in &lsdas {
            offsets.push(d.len());
            d.extend_from_slice(lsda);
            d.resize(d.len().next_multiple_of(4), 0);
        }
        let end = d.len();
        let put = |d: &mut [u8], at: usize, v: &[u8]| d[at..at + v.len()].copy_from_slice(v);
        // LC_SEGMENT_64 __TEXT, two sections.
        put(&mut d, 32, &0x19u32.to_le_bytes());
        put(&mut d, 36, &(commands as u32).to_le_bytes());
        put(&mut d, 40, b"__TEXT");
        put(&mut d, 56, &0x1_0000_0000u64.to_le_bytes());
        put(&mut d, 96, &2u32.to_le_bytes());
        for (k, (name, start, stop)) in [(&b"__unwind_info"[..], info, except), (b"__gcc_except_tab", except, end)].into_iter().enumerate() {
            let at = 104 + 80 * k;
            put(&mut d, at, name);
            put(&mut d, at + 16, b"__TEXT");
            put(&mut d, at + 32, &(0x1_0000_0000 + start as u64).to_le_bytes());
            put(&mut d, at + 40, &((stop - start) as u64).to_le_bytes());
            put(&mut d, at + 48, &(start as u32).to_le_bytes());
        }
        let header = [1u32, 28, 0, 28, 0, index as u32, 2];
        for (k, v) in header.iter().enumerate() {
            put(&mut d, info + 4 * k, &v.to_le_bytes());
        }
        let last = (lsda_at + 8 * n as usize) as u32;
        for (k, v) in [0x1000, 0, lsda_at as u32, 0x1000 + 128 * n, 0, last].iter().enumerate() {
            put(&mut d, info + index + 4 * k, &v.to_le_bytes());
        }
        for (k, &offset) in offsets.iter().enumerate() {
            put(&mut d, info + lsda_at + 8 * k, &(0x1000 + 128 * k as u32).to_le_bytes());
            put(&mut d, info + lsda_at + 8 * k + 4, &(offset as u32).to_le_bytes());
        }
        d
    }

    /// The call-site layer as asked, whatever the level: at level 2 with `call_sites(true)`,
    /// never with `call_sites(false)`.
    #[test]
    fn call_site_switch_wins_over_the_level() {
        let (base, new) = (elf(80, 80, 0), elf(80, 30, 40));
        let delta = |options: crate::Options| {
            let d = crate::encode_with(&base, &new, options.threads(1));
            assert_eq!(crate::decode(&base, &d).unwrap(), new);
            d
        };
        assert_ne!(delta(crate::Options::level(2)), delta(crate::Options::level(2).call_sites(true)));
        assert_ne!(delta(crate::Options::level(3)), delta(crate::Options::level(3).call_sites(false)));
    }

    /// Mach-O images' tables are found through `__unwind_info`, and come back.
    #[test]
    fn macho_tables_come_back() {
        let (base, new) = (macho(80, 80, 0), macho(80, 30, 40));
        assert_eq!(tables(&base, crate::Lim::none(usize::MAX)).unwrap().0.len(), 80);
        let (base_rows, side, taken) = plan(&base, &new).unwrap();
        assert_eq!(taken.len(), 50);
        let rows = crate::encode_with(&base_rows, &side, crate::Options::level(3));
        let mut out = new.clone();
        for &(s, e) in &taken {
            out[s..e].fill(0);
        }
        fill(&mut out, &base, &rows, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(out, new);
        let delta = crate::encode_with(&base, &new, crate::Options::level(3).threads(1));
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    /// The layer finds every table, takes the changed ones, and the decoder writes them back.
    #[test]
    fn changed_tables_come_back() {
        let (base, new) = (elf(80, 80, 0), elf(80, 30, 40));
        assert_eq!(tables(&base, crate::Lim::none(usize::MAX)).unwrap().0.len(), 80);
        let (base_rows, side, taken) = plan(&base, &new).unwrap();
        assert_eq!(taken.len(), 50);
        assert_eq!(base_rows.len(), 80 * 3 * 16);
        assert_eq!(side[..3], [50, 30, 0]);
        let rows = crate::encode_with(&base_rows, &side, crate::Options::level(3));
        let mut out = new.clone();
        for &(s, e) in &taken {
            out[s..e].fill(0);
        }
        let mut delta = Vec::new();
        crate::write_varint(&mut delta, rows.len() as u64);
        delta.extend_from_slice(&rows);
        let (rows, rest) = split(&delta).unwrap();
        assert_eq!(rest, b"");
        fill(&mut out, &base, rows, crate::Lim::none(usize::MAX)).unwrap();
        assert_eq!(out, new);
        assert!(plan(&base, &base).is_none());
    }

    /// The layer's delta made by hand (header, rows, the delta of the zeroed new data) decodes
    /// through every decoder; damaged ones fail cleanly.
    #[test]
    fn layer_deltas_decode() {
        let (base, new) = (elf(400, 400, 0), elf(400, 100, 0));
        let (base_rows, side, taken) = plan(&base, &new).unwrap();
        let mut zeroed = new.clone();
        for &(s, e) in &taken {
            zeroed[s..e].fill(0);
        }
        let rows = crate::encode_with(&base_rows, &side, crate::Options::level(3));
        // Below the default level: no layer inside the layer.
        let inner = crate::encode_with(&base, &zeroed, crate::Options::level(2));
        let mut delta = vec![crate::filter::FILTER_BYTE];
        crate::write_varint(&mut delta, CALL_SITES);
        crate::write_varint(&mut delta, rows.len() as u64);
        delta.extend_from_slice(&rows);
        delta.extend_from_slice(&inner);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        #[cfg(feature = "std")]
        {
            let mut out = Vec::new();
            crate::decode_stream(&base, &delta[..], &mut out, crate::DecodeOptions::default()).unwrap();
            assert_eq!(out, new);
            let (mut owned, mut out) = (base.clone(), Vec::new());
            crate::decode_stream_mut(&mut owned, &delta[..], &mut out, crate::DecodeOptions::default()).unwrap();
            assert!(out == new && owned == base);
        }
        for cut in [delta.len() - 1, 6, 4] {
            assert!(crate::decode(&base, &delta[..cut]).is_err());
        }
        let encoded = crate::encode_with(&base, &new, crate::Options::level(1));
        assert_ne!(encoded.get(..2), Some(&[crate::filter::FILTER_BYTE, CALL_SITES as u8][..]));
    }

    #[test]
    fn landing_pads_come_back() {
        for pad in [0, 1, 5, 0x8000_0000, u32::MAX] {
            for landing in [0, 1, 5, pad, pad.wrapping_add(1), pad.wrapping_sub(1), 0x8000_0000, u32::MAX] {
                assert_eq!(pad_of(pad_step(landing, pad), pad), landing, "{landing} after {pad}");
            }
        }
    }

    /// Rows are taken only in shortest form and below 2^32.
    #[test]
    fn rows_only_in_shortest_form() {
        let mut out = Vec::new();
        assert!(rows(&[1, 2, 3, 4], &mut out) && out.len() == 16);
        assert!(!rows(&[0x81, 0, 2, 3, 4], &mut out));
        assert!(rows(&[0xff, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0], &mut out));
        assert!(!rows(&[0xff, 0xff, 0xff, 0xff, 0x1f, 0, 0, 0], &mut out));
        assert!(!rows(&[1, 2, 3], &mut out) && out.len() == 32);
    }

    #[test]
    fn shortest_lengths() {
        for (v, n) in [(0, 1), (1, 1), (127, 1), (128, 2), (16383, 2), (16384, 3), (u32::MAX, 5)] {
            assert_eq!(uleb_len(v), n, "{v}");
        }
    }
}
