//! Stored deltas (`tests/data/golden`): each decodes to its new data, and today's encoder writes
//! exactly those bytes, so a change to the format (or to what the encoder chooses) shows up
//! here. After an intended change, rewrite them with `NDELTA_BLESS=1 cargo test --test golden`
//! and say why in the commit.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::path::PathBuf;

/// Deterministic text: lines of words from a small vocabulary.
fn text(seed: u64, lines: usize) -> Vec<u8> {
    let words = ["let", "value", "count", "fn", "return", "if", "else", "result", "name", "index", "{", "}", "=", ";"];
    let mut state = seed;
    let mut out = Vec::new();
    for _ in 0..lines {
        for _ in 0..6 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.extend_from_slice(words[(state >> 40) as usize % words.len()].as_bytes());
            out.push(b' ');
        }
        out.push(b'\n');
    }
    out
}

/// Deterministic prose: sentences of words made of syllables, frequent words more often (as
/// in text), `sentences` of them from `seed`.
fn prose(seed: u64, sentences: usize) -> Vec<u8> {
    let syllables = ["ka", "lo", "mi", "ren", "dor", "sa", "vel", "tum", "ri", "on", "pa", "ste", "gu", "lin", "ar", "be"];
    let words: Vec<String> = (0..400)
        .map(|k| (0..2 + k % 2).map(|j| syllables[(k * 7 + j * 5 + k / 16) % syllables.len()]).collect())
        .collect();
    let mut state = seed;
    let mut next = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let mut out = Vec::new();
    for s in 0..sentences {
        let count = 5 + next() as usize % 10;
        for w in 0..count {
            // A square of a uniform pick: low ranks (frequent words) more often.
            let r = next() as usize % 400;
            let word = &words[r * r / 400];
            if w == 0 {
                out.extend_from_slice(word[..1].to_uppercase().as_bytes());
                out.extend_from_slice(&word.as_bytes()[1..]);
            } else {
                out.push(b' ');
                out.extend_from_slice(word.as_bytes());
            }
        }
        out.extend_from_slice(if s % 4 == 3 { b".\n" } else { b". " });
    }
    out
}

/// Deterministic bytes with structure (a little-endian counter table and noise).
fn binary(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|i| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            if i % 8 < 4 { ((i / 8) >> (8 * (i % 8))) as u8 } else { (state >> 56) as u8 }
        })
        .collect()
}

/// A zip archive of stored-name, deflated entries (local headers only, as the tests' others).
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, plain) in entries {
        let data = miniz_oxide::deflate::compress_to_vec(plain, 6);
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&data);
    }
    out
}

/// A gzip member of `plain` (deflate level 9, no name, no checksum check needed by the layer).
fn gzip(plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    out.extend(miniz_oxide::deflate::compress_to_vec(plain, 9));
    let crc = crc32(plain);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// An ELF64 file whose one RELA table holds `(offset, addend)` entries, then `filler`.
fn elf(entries: &[(u64, u64)], filler: &[u8]) -> Vec<u8> {
    let table = 0x100;
    let mut data = vec![0u8; table];
    data[..6].copy_from_slice(b"\x7fELF\x02\x01");
    for &(offset, addend) in entries {
        data.extend_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(&8u64.to_le_bytes());
        data.extend_from_slice(&addend.to_le_bytes());
    }
    let size = data.len() - table;
    data.extend_from_slice(filler);
    let shoff = data.len();
    data[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    data[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    data[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes());
    let mut header = [0u8; 0x40];
    data.extend_from_slice(&header);
    header[4..8].copy_from_slice(&4u32.to_le_bytes());
    header[0x18..0x20].copy_from_slice(&(table as u64).to_le_bytes());
    header[0x20..0x28].copy_from_slice(&(size as u64).to_le_bytes());
    header[0x38..0x40].copy_from_slice(&24u64.to_le_bytes());
    data.extend_from_slice(&header);
    data
}

/// An x86-64 ELF64 file as GNU ld links one: a RELA table of 300 RELATIVE entries whose words,
/// in a writable section after it, hold their addends too, the targets from the 100th on
/// `shift` bytes later; then `filler` and the section headers.
fn elf_addends(shift: u64, filler: &[u8]) -> Vec<u8> {
    let (table, n) = (0x100, 300);
    let words = table + 24 * n;
    let addr = 0x20_0000 + words as u64;
    let mut data = vec![0u8; table];
    data[..6].copy_from_slice(b"\x7fELF\x02\x01");
    data[0x12..0x14].copy_from_slice(&62u16.to_le_bytes());
    let addends: Vec<u64> = (0..n as u64).map(|k| 0x40_0000 + 16 * k + if k >= 100 { shift } else { 0 }).collect();
    for (k, &addend) in addends.iter().enumerate() {
        for v in [addr + 8 * k as u64, 8, addend] {
            data.extend_from_slice(&v.to_le_bytes());
        }
    }
    for &addend in &addends {
        data.extend_from_slice(&addend.to_le_bytes());
    }
    data.extend_from_slice(filler);
    let shoff = data.len();
    data[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    data[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    data[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
    data.extend_from_slice(&[0u8; 0x40]);
    // Type, flags, address, offset, size, entry size.
    for fields in [[4, 0, 0, table as u64, 24 * n as u64, 24], [1, 3, addr, words as u64, 8 * n as u64, 0]] {
        let mut header = [0u8; 0x40];
        header[4..8].copy_from_slice(&(fields[0] as u32).to_le_bytes());
        for (k, at) in [(1, 8), (2, 0x10), (3, 0x18), (4, 0x20), (5, 0x38)] {
            header[at..at + 8].copy_from_slice(&fields[k].to_le_bytes());
        }
        data.extend_from_slice(&header);
    }
    data
}

/// `v` as ULEB128 into `out`.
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
#[allow(clippy::cast_possible_truncation)]
fn lsda_records(n: u32, from: u32, shift: u32) -> Vec<Vec<u8>> {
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
/// call sites in `.gcc_except_table` (`lsda_records`).
#[allow(clippy::cast_possible_truncation)]
fn elf_call_sites(n: u32, from: u32, shift: u32) -> Vec<u8> {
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
#[allow(clippy::cast_possible_truncation)]
fn macho_call_sites(n: u32, from: u32, shift: u32) -> Vec<u8> {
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


/// An ELF64 file with unwind tables for 200 functions of a `seed`'s sizes, the functions from
/// the 50th on `shift` bytes later: `.eh_frame_hdr`, `.eh_frame` (a CIE and one FDE per
/// function), the section names and headers.
#[allow(clippy::cast_possible_truncation)]
fn elf_unwind(seed: u64, shift: u32) -> Vec<u8> {
    let mut rng = Rng(seed);
    let addr = |at: usize| 0x40_0000 + at as u32;
    let n = 200;
    let mut code = 0x1000;
    let functions: Vec<(u32, u32)> = (0..n)
        .map(|k| {
            code += 16 + rng.below(64) as u32 + if k == 50 { shift } else { 0 };
            let f = (code, 16 + rng.below(800) as u32);
            code += f.1;
            f
        })
        .collect();
    let (hdr, frames) = (0x40, 0x40 + 12 + 8 * n);
    let mut data = vec![0u8; frames];
    data[..6].copy_from_slice(b"\x7fELF\x02\x01");
    data.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1, 0x1b, 0, 0, 0]);
    let mut table = Vec::new();
    for &(begin, length) in &functions {
        let at = data.len();
        table.push((begin.wrapping_sub(addr(hdr)), addr(at).wrapping_sub(addr(hdr))));
        data.extend_from_slice(&24u32.to_le_bytes());
        data.extend_from_slice(&((at + 4 - frames) as u32).to_le_bytes());
        data.extend_from_slice(&begin.wrapping_sub(addr(at + 8)).to_le_bytes());
        data.extend_from_slice(&length.to_le_bytes());
        data.extend_from_slice(&[0, 0x41, 0x0e, 0x10, 0x86, 0x02, 0x43, 0x0d, 0x06, 0, 0, 0]);
    }
    data.extend_from_slice(&[0; 4]);
    data[hdr..hdr + 4].copy_from_slice(&[1, 0x1b, 3, 0x3b]);
    data[hdr + 4..hdr + 8].copy_from_slice(&((frames - hdr - 4) as u32).to_le_bytes());
    data[hdr + 8..hdr + 12].copy_from_slice(&(n as u32).to_le_bytes());
    for (k, (begin, fde)) in table.into_iter().enumerate() {
        data[hdr + 12 + 8 * k..hdr + 16 + 8 * k].copy_from_slice(&begin.to_le_bytes());
        data[hdr + 16 + 8 * k..hdr + 20 + 8 * k].copy_from_slice(&fde.to_le_bytes());
    }
    let sections = [(1u32, hdr, frames), (15, frames, data.len())];
    let names = data.len();
    data.extend_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0.shstrtab\0");
    let shoff = data.len();
    data[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    data[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    data[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes());
    data[0x3e..0x40].copy_from_slice(&3u16.to_le_bytes());
    data.extend_from_slice(&[0u8; 0x40]);
    for (name, start, end) in sections.into_iter().chain([(25, names, shoff)]) {
        let mut header = [0u8; 0x40];
        header[..4].copy_from_slice(&name.to_le_bytes());
        header[4] = if name == 25 { 3 } else { 1 };
        header[0x10..0x18].copy_from_slice(&u64::from(addr(start)).to_le_bytes());
        header[0x18..0x20].copy_from_slice(&(start as u64).to_le_bytes());
        header[0x20..0x28].copy_from_slice(&((end - start) as u64).to_le_bytes());
        data.extend_from_slice(&header);
    }
    data
}

/// A thin x86-64 Mach-O image with unwind tables for 200 functions, those from the 50th on
/// `shift` bytes later: a `__TEXT` segment with `__unwind_info` (two compressed pages whose
/// encodings point to FDEs) and `__eh_frame` (one CIE, an FDE per function, 64-bit pointers).
#[allow(clippy::cast_possible_truncation)]
fn macho_unwind(shift: u32) -> Vec<u8> {
    let (n, base) = (200usize, 0x1_0000_0000u64);
    let commands = 72 + 2 * 80u32;
    let functions: Vec<(u32, u32)> =
        (0..n as u32).map(|k| (0x4000 + 64 * k + 8 * (k * k % 5) + if k >= 50 { shift } else { 0 }, 40 + k * 37 % 23)).collect();
    let end = functions[n - 1].0 + 128;
    let (info_at, pages) = (0x400usize, 2usize);
    let page_at = 32 + 12 * (pages + 1);
    let page_len = 12 + 8 * (n / pages);
    let frames_at = info_at + page_at + pages * page_len;
    let mut d = vec![0u8; frames_at];
    d[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
    d[4..8].copy_from_slice(&0x0100_0007u32.to_le_bytes());
    for (at, v) in [(16, 1), (20, commands), (32, 0x19), (36, commands)] {
        d[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[40..46].copy_from_slice(b"__TEXT");
    d[56..64].copy_from_slice(&base.to_le_bytes());
    d[96] = 2;
    let info = &mut d[info_at..];
    for (k, v) in [1u32, 28, 1, 0, 0, 32, pages as u32 + 1, 0x0200_1000].iter().enumerate() {
        info[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
    }
    for p in 0..=pages {
        let first = functions.get(p * n / pages).map_or(end, |f| f.0);
        let page = if p < pages { (page_at + p * page_len) as u32 } else { 0 };
        let entry = [first, page, page_at as u32];
        info[32 + 12 * p..44 + 12 * p].copy_from_slice(&entry.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
    }
    for p in 0..pages {
        let (page, count) = (page_at + p * page_len, n / pages);
        let header = [3u16, 0, 12, count as u16, 12 + 4 * count as u16, count as u16];
        info[page..page + 12].copy_from_slice(&header.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
        for j in 0..count {
            let k = p * count + j;
            let entry = ((1 + j as u32) << 24) | (functions[k].0 - functions[p * count].0);
            info[page + 12 + 4 * j..page + 16 + 4 * j].copy_from_slice(&entry.to_le_bytes());
            let encoding = 0x0400_0000 | (20 + 36 * k as u32);
            info[page + 12 + 4 * (count + j)..page + 16 + 4 * (count + j)].copy_from_slice(&encoding.to_le_bytes());
        }
    }
    d.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1, 0x10, 0, 0, 0]);
    for (k, &(offset, length)) in functions.iter().enumerate() {
        let at = d.len() - frames_at;
        let address = base + d.len() as u64 + 8;
        d.extend_from_slice(&32u32.to_le_bytes());
        d.extend_from_slice(&((at + 4) as u32).to_le_bytes());
        d.extend_from_slice(&(base + u64::from(offset)).wrapping_sub(address).to_le_bytes());
        d.extend_from_slice(&u64::from(length + 4 * (k as u32 % 3)).to_le_bytes());
        d.extend_from_slice(&[0, 0x41, 0x0e, 0x10, 0x86, 0x02, 0x43, 0x0d, 0x06, 0, 0, 0]);
    }
    d.extend_from_slice(&[0; 4]);
    let sections = [(&b"__unwind_info"[..], info_at, frames_at - info_at), (b"__eh_frame", frames_at, d.len() - frames_at)];
    for (k, (name, at, len)) in sections.into_iter().enumerate() {
        let section = 104 + 80 * k;
        d[section..section + name.len()].copy_from_slice(name);
        d[section + 16..section + 22].copy_from_slice(b"__TEXT");
        d[section + 32..section + 40].copy_from_slice(&(base + at as u64).to_le_bytes());
        d[section + 40..section + 48].copy_from_slice(&(len as u64).to_le_bytes());
        d[section + 48..section + 52].copy_from_slice(&(at as u32).to_le_bytes());
    }
    d
}

/// An x86-64 PE32+ image with unwind data for 200 functions, those from the 50th on `shift`
/// bytes later: one section (its addresses its file offsets) holding, per function, an unwind
/// record, every other one with a handler and a C++ `FuncInfo` (unwind and IP-to-state maps),
/// then the exception table.
#[allow(clippy::cast_possible_truncation)]
fn pe_unwind(shift: u32) -> Vec<u8> {
    let n = 200u32;
    let mut d = vec![0u8; 0x400];
    d[..2].copy_from_slice(b"MZ");
    d[0x3c] = 0x40;
    d[0x40..0x44].copy_from_slice(b"PE\0\0");
    d[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
    d[0x46] = 1;
    d[0x54] = 0xf0;
    d[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
    d[0x58 + 108] = 16;
    let mut functions = Vec::new();
    for k in 0..n {
        let begin = 0x1_0000 + 96 * k + 8 * (k * k % 5) + if k >= 50 { shift } else { 0 };
        let record = d.len() as u32;
        if k % 2 == 0 {
            let info = record + 16;
            d.extend_from_slice(&[0x09, 4, 2, 0, 0x04, 0x02, 0x00, 0x03]);
            d.extend_from_slice(&0x2000u32.to_le_bytes());
            d.extend_from_slice(&info.to_le_bytes());
            let (states, ips) = (2 + k % 3, 3 + k % 4);
            let fields = [0x1993_0522, states, info + 40, 0, 0, ips, info + 40 + 8 * states, 0, 0, 0];
            d.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
            for j in 0..states {
                d.extend([j.wrapping_sub(1), begin + 0x40 + 8 * j].iter().flat_map(|v| v.to_le_bytes()));
            }
            for j in 0..ips {
                d.extend([begin + 6 * j * j, j.wrapping_sub(1)].iter().flat_map(|v| v.to_le_bytes()));
            }
        } else {
            d.extend_from_slice(&[0x01, 4, 1, 0, 0x04, 0x02, 0, 0]);
        }
        functions.push((begin, begin + 80, record));
    }
    let pdata = d.len();
    d.extend(functions.iter().flat_map(|&(b, e, r)| [b, e, r]).flat_map(u32::to_le_bytes));
    let size = (d.len() - 0x400) as u32;
    d[0x58 + 136..0x58 + 140].copy_from_slice(&(pdata as u32).to_le_bytes());
    d[0x58 + 140..0x58 + 144].copy_from_slice(&(12 * n).to_le_bytes());
    let section = 0x58 + 0xf0;
    for (k, v) in [size, 0x400, size, 0x400].iter().enumerate() {
        d[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    d
}

/// A PE32+ image with one base-relocation table: `pages` blocks of `offsets` (DIR64 entries).
fn pe(pages: &[u32], offsets: &[u16]) -> Vec<u8> {
    let raw = 0x400;
    let mut table = Vec::new();
    for &page in pages {
        table.extend_from_slice(&page.to_le_bytes());
        table.extend_from_slice(&(8 + 2 * offsets.len() as u32).to_le_bytes());
        for &o in offsets {
            table.extend_from_slice(&(0xa000 | o).to_le_bytes());
        }
    }
    let mut data = vec![0u8; raw];
    data[..2].copy_from_slice(b"MZ");
    data[0x3c] = 0x40;
    data[0x40..0x44].copy_from_slice(b"PE\0\0");
    data[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
    data[0x46] = 1;
    data[0x54] = 0xf0;
    let header = 0x58;
    data[header..header + 2].copy_from_slice(&0x20bu16.to_le_bytes());
    data[header + 108] = 16;
    let size = table.len() as u32;
    data[header + 152..header + 156].copy_from_slice(&0x1000u32.to_le_bytes());
    data[header + 156..header + 160].copy_from_slice(&size.to_le_bytes());
    let section = header + 0xf0;
    for (k, v) in [size, 0x1000, size, raw as u32].iter().enumerate() {
        data[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&table);
    data
}

/// An `AArch64` ELF image: one executable segment of code (BL, B.cond, ADRP and ADD pairs among
/// other words, `gap` words of new code inserted at its middle, which moves the targets after
/// it) and a table of `data` after it.
fn elf_arm64(seed: u64, gap: usize, data: &[u8]) -> Vec<u8> {
    let code_at = 0x100;
    let mut rng = Rng(seed);
    let mut ops: Vec<(u8, usize)> = (0..3000).map(|_| (rng.below(5) as u8, rng.below(3000))).collect();
    ops.splice(1500..1500, (0..gap).map(|_| (4, 0)));
    let code_end = code_at + 4 * ops.len();
    let data_at = code_end.next_multiple_of(4096);
    let mut out = vec![0u8; data_at];
    let mut filler = Rng(seed + 1);
    for (i, &(op, target)) in ops.iter().enumerate() {
        let at = code_at + 4 * i;
        let to = code_at + 4 * (target * ops.len() / 3000);
        // Both a multiple of 4: the field's bits of the word distance.
        let words = (to as u32).wrapping_sub(at as u32) >> 2;
        let word: u32 = match op {
            0 => 0x9400_0000 | (words & 0x03ff_ffff),
            1 => 0x5400_0000 | ((words & 0x7ffff) << 5) | (filler.below(16) as u32),
            2 => {
                let page = (((data_at + 8 * (target % 256)) >> 12) as u32).wrapping_sub((at >> 12) as u32);
                0x9000_0000 | ((page & 3) << 29) | (((page >> 2) & 0x7ffff) << 5) | 3
            }
            3 => 0x9100_0000 | (((8 * (target % 256)) as u32 & 0xfff) << 10) | (3 << 5) | 3,
            _ => 0x8b00_0000 | (filler.next() as u32 & 0x00ff_ffff),
        };
        out[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(data);
    out[..6].copy_from_slice(b"\x7fELF\x02\x01");
    out[16] = 2;
    out[18] = 183;
    out[0x20] = 64;
    out[0x36] = 56;
    out[0x38] = 1;
    // PT_LOAD, R and X, the code from its start.
    out[64..72].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
    out[64 + 8..64 + 16].copy_from_slice(&(code_at as u64).to_le_bytes());
    out[64 + 32..64 + 40].copy_from_slice(&((code_end - code_at) as u64).to_le_bytes());
    out
}

/// [`elf_arm64`] with a RELA table of 100 entries and section headers after it, so that above the
/// default level the table filter takes the ARM64 code with it (filter 6 plus 128).
fn elf_arm64_rela(seed: u64, gap: usize, data: &[u8]) -> Vec<u8> {
    let mut out = elf_arm64(seed, gap, data);
    let table = out.len().next_multiple_of(8);
    out.resize(table, 0);
    for k in 0..100u64 {
        for v in [0x10_0000 + 8 * k, 1027, 0x40_0000 + 16 * k] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    let shoff = out.len();
    out[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    out[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    out[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 0x40]);
    let mut header = [0u8; 0x40];
    header[4] = 4;
    header[0x18..0x20].copy_from_slice(&(table as u64).to_le_bytes());
    header[0x20..0x28].copy_from_slice(&(2400u64).to_le_bytes());
    header[0x38] = 24;
    out.extend_from_slice(&header);
    out
}

/// A Go 1.20+ ELF image's function table: 400 functions/// A Go 1.20+ ELF image's function table: 400 functions (`extra` more inserted at the
/// middle, which moves the code, names and pc-tables of those after them), each with a
/// record of the fixed fields, two pcdata and two funcdata offsets, after `filler`.
fn go_elf(seed: u64, extra: usize, filler: &[u8]) -> Vec<u8> {
    let mut rng = Rng(seed);
    // Code, name and pc-table sizes and first lines of the functions.
    let mut funcs: Vec<[u32; 4]> = (0..400).map(|_| [32 * (1 + rng.below(40)) as u32, 8 + rng.below(40) as u32, 6 + rng.below(30) as u32, rng.below(900) as u32]).collect();
    let mut more = Rng(seed + 1);
    funcs.splice(200..200, (0..extra).map(|_| [64, 12 + more.below(20) as u32, 9, more.below(900) as u32]));
    let mut out = vec![0u8; 64];
    out[..6].copy_from_slice(b"\x7fELF\x02\x01");
    out[16] = 2;
    out.extend_from_slice(filler);
    out.resize(out.len().next_multiple_of(8), 0);
    let n = funcs.len();
    let (table, records) = (72, 72 + 8 * (n + 1));
    let mut header = vec![0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8];
    for v in [n, 1, 0x40_1000, 72, 72, 72, 72, table] {
        header.extend_from_slice(&(v as u64).to_le_bytes());
    }
    let mut pcln = vec![0u8; records - 72 + 60 * n];
    let (mut code, mut name, mut pc) = (0u32, 0u32, 0u32);
    for (k, f) in funcs.iter().enumerate() {
        let record = records + 60 * k;
        let fields = [code, name, 8, 0, pc, pc + f[2] / 3, pc + 2 * f[2] / 3, 2, 0, f[3], 0, pc + f[2], 0, 40 * k as u32, u32::MAX];
        for (i, v) in fields.iter().enumerate() {
            pcln[record - 72 + 4 * i..][..4].copy_from_slice(&v.to_le_bytes());
        }
        // Two funcdata: the last is nil.
        pcln[record - 72 + 43] = 2;
        pcln[table - 72 + 8 * k..][..8].copy_from_slice(&[code.to_le_bytes(), ((record - table) as u32).to_le_bytes()].concat());
        (code, name, pc) = (code + f[0], name + f[1], pc + f[2] + 4);
    }
    pcln[table - 72 + 8 * n..][..4].copy_from_slice(&code.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&pcln);
    out
}

/// A thin x86-64 Mach-O image: one `__TEXT` segment with a `__text` section of code (calls
/// and RIP-relative loads among other bytes, `gap` bytes of new code inserted at its middle,
/// which moves the targets after it) and a `__const` section of `data`.
fn macho_x64(seed: u64, gap: usize, data: &[u8]) -> Vec<u8> {
    let code_at = 0x400;
    let mut rng = Rng(seed);
    let mut ops: Vec<(u8, usize)> = (0..3000).map(|_| (rng.below(4) as u8, rng.below(3000))).collect();
    ops.splice(1500..1500, (0..gap).map(|_| (3, 0)));
    // Positions of the instructions, then the code with their fields.
    let size = |op: u8| [5, 7, 3, 1][usize::from(op)];
    let starts: Vec<usize> = ops.iter().scan(code_at, |at, &(op, _)| Some(core::mem::replace(at, *at + size(op)))).collect();
    let code_end = starts.last().unwrap() + size(ops.last().unwrap().0);
    let const_at = code_end.next_multiple_of(16);
    let mut out = vec![0u8; const_at];
    let mut filler = Rng(seed + 1);
    for (&(op, target), &at) in ops.iter().zip(&starts) {
        let field = |to: usize| (to as u32).wrapping_sub((at + size(op)) as u32).to_le_bytes();
        match op {
            0 => {
                out[at] = 0xe8;
                out[at + 1..at + 5].copy_from_slice(&field(starts[target * starts.len() / 3000]));
            }
            1 => {
                out[at..at + 3].copy_from_slice(&[0x48, 0x8b, 0x05]);
                out[at + 3..at + 7].copy_from_slice(&field(const_at + 8 * (target % 256)));
            }
            2 => out[at..at + 3].copy_from_slice(&[0x48, 0x89, 0xc0 | (filler.below(64) as u8)]),
            _ => out[at] = 0x50 + filler.below(8) as u8,
        }
    }
    out.extend_from_slice(data);
    out[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01]);
    out[8..24].copy_from_slice(&[3, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 232, 0, 0, 0]);
    let segment = 32;
    out[segment..segment + 8].copy_from_slice(&[0x19, 0, 0, 0, 232, 0, 0, 0]);
    out[segment + 8..segment + 14].copy_from_slice(b"__TEXT");
    let len = out.len() as u64;
    out[segment + 48..segment + 56].copy_from_slice(&len.to_le_bytes());
    out[segment + 56] = 5;
    out[segment + 60] = 5;
    out[segment + 64] = 2;
    for (k, (name, at, len, flags)) in
        [(&b"__text"[..], code_at, code_end - code_at, 0x8000_0400u32), (b"__const", const_at, data.len(), 0)].into_iter().enumerate()
    {
        let section = segment + 72 + 80 * k;
        out[section..section + name.len()].copy_from_slice(name);
        out[section + 16..section + 22].copy_from_slice(b"__TEXT");
        out[section + 40..section + 48].copy_from_slice(&(len as u64).to_le_bytes());
        out[section + 48..section + 52].copy_from_slice(&(at as u32).to_le_bytes());
        out[section + 64..section + 68].copy_from_slice(&flags.to_le_bytes());
    }
    out
}

/// A PNG chunk: length, type, data, CRC.
fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut typed = kind.to_vec();
    typed.extend_from_slice(data);
    out.extend_from_slice(&typed);
    out.extend_from_slice(&crc32(&typed).to_be_bytes());
}

/// An 8-bit grey PNG of `rows` (filter byte 0 each), its zlib stream at level 6.
fn png(width: u32, rows: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&(rows.len() as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &ihdr);
    let raw: Vec<u8> = rows.iter().flat_map(|r| core::iter::once(0).chain(r.iter().copied())).collect();
    chunk(&mut out, *b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6));
    chunk(&mut out, *b"IEND", &[]);
    out
}

/// A minimal PDF whose one content stream is `plain`, deflated (zlib, level 6).
fn pdf(plain: &[u8]) -> Vec<u8> {
    let data = miniz_oxide::deflate::compress_to_vec_zlib(plain, 6);
    let mut out = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec();
    out.extend_from_slice(format!("3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n", data.len()).as_bytes());
    out.extend_from_slice(&data);
    out.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
    out
}

/// Base64 lines of `bytes` (76 characters a line), between text.
fn base64_doc(bytes: &[u8], seed: u64) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = Vec::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (k, &b)| n | u32::from(b) << (16 - 8 * k));
        for k in 0..4 {
            encoded.push(if k <= chunk.len() { ALPHABET[(n >> (18 - 6 * k)) as usize & 63] } else { b'=' });
        }
    }
    let mut out = text(seed, 20);
    for line in encoded.chunks(76) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.extend_from_slice(&text(seed + 1, 20));
    out
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    #[allow(clippy::cast_possible_truncation)]
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// A small DEX file: `strings` sorted names, a type per name, one proto, a field and a
/// method per type, one class whose methods run code referencing them all.
fn dex(strings: &[String], seed: u64) -> Vec<u8> {
    let n = strings.len();
    let mut rng = Rng(seed);
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let proto_off = type_off + 4 * n;
    let field_off = proto_off + 12;
    let method_off = field_off + 8 * n;
    let class_off = method_off + 8 * n;
    let data_off = class_off + 32;
    let mut d = vec![0u8; data_off];
    d[..8].copy_from_slice(b"dex\n035\0");
    #[allow(clippy::cast_possible_truncation)]
    let put = |d: &mut Vec<u8>, at: usize, v: usize| {
        d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
    };
    let tables = [
        (n, str_off),
        (n, type_off),
        (1, proto_off),
        (n, field_off),
        (n, method_off),
        (1, class_off),
    ];
    for (k, (count, off)) in tables.into_iter().enumerate() {
        put(&mut d, 0x38 + 8 * k, count);
        put(&mut d, 0x3c + 8 * k, off);
    }
    for (i, name) in strings.iter().enumerate() {
        let at = d.len();
        put(&mut d, str_off + 4 * i, at);
        #[allow(clippy::cast_possible_truncation)]
        d.push(name.len() as u8);
        d.extend_from_slice(name.as_bytes());
        d.push(0);
        put(&mut d, type_off + 4 * i, i);
        #[allow(clippy::cast_possible_truncation)]
        let i16 = (i as u16).to_le_bytes();
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&i16);
        d[field_off + 8 * i + 2..field_off + 8 * i + 4].copy_from_slice(&i16);
        put(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&i16);
        put(&mut d, method_off + 8 * i + 4, i);
    }
    while !d.len().is_multiple_of(4) {
        d.push(0);
    }
    // Code: per method, a few instructions referencing strings, types, fields and methods.
    let mut codes = Vec::new();
    for _ in 0..n {
        let at = d.len();
        let mut insns: Vec<u16> = Vec::new();
        for _ in 0..12 {
            #[allow(clippy::cast_possible_truncation)]
            let target = rng.below(n) as u16;
            match rng.below(4) {
                0 => insns.extend([0x001a, target]),
                1 => insns.extend([0x0022, target]),
                2 => insns.extend([0x0152, target]),
                _ => insns.extend([0x106e, target, 0]),
            }
        }
        insns.push(0x000e);
        d.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        #[allow(clippy::cast_possible_truncation)]
        d.extend_from_slice(&(insns.len() as u32).to_le_bytes());
        d.extend(insns.iter().flat_map(|u| u.to_le_bytes()));
        while !d.len().is_multiple_of(4) {
            d.push(0);
        }
        codes.push(at);
    }
    let class_data = d.len();
    put(&mut d, class_off + 24, class_data);
    let uleb = |d: &mut Vec<u8>, mut v: usize| loop {
        #[allow(clippy::cast_possible_truncation)]
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            d.push(b);
            break;
        }
        d.push(b | 0x80);
    };
    for v in [0, 0, n, 0] {
        uleb(&mut d, v);
    }
    for (i, &code) in codes.iter().enumerate() {
        uleb(&mut d, usize::from(i > 0));
        uleb(&mut d, 1);
        uleb(&mut d, code);
    }
    d
}

/// A thin ARM64 Mach-O image of `pages` 4 KiB pages from `seed` (`shift` new bytes at the
/// start, which change every page after), signed ad hoc: one `LC_CODE_SIGNATURE` whose code
/// directory hashes every page with SHA-256.
fn macho_signed(seed: u64, pages: usize, shift: usize) -> Vec<u8> {
    let mut out = vec![0u8; 48];
    out[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
    out[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
    out[12] = 2;
    out[16] = 1;
    out[20] = 16;
    out.extend((0..shift).map(|i| (i * 7) as u8));
    let noise = binary(seed, pages * 4096);
    out.extend(noise[..pages * 4096 - 48 - shift].iter().enumerate().map(|(i, &b)| if i % 16 < 12 { (i / 64) as u8 } else { b }));
    let (limit, n) = (out.len(), pages);
    for (at, v) in [(32, 0x1d), (36, 16), (40, limit), (44, 116 + 32 * n)] {
        out[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
    }
    let mut blob = Vec::new();
    for v in [0xfade_0cc0, 116 + 32 * n, 1, 0, 20, 0xfade_0c02, 96 + 32 * n, 0x2_0400, 0, 96, 88, 0, n, limit] {
        blob.extend_from_slice(&(v as u32).to_be_bytes());
    }
    blob.extend_from_slice(&[32, 2, 0, 12]);
    blob.resize(20 + 88, 0);
    blob.extend_from_slice(b"test\0\0\0\0");
    for page in out.chunks(4096) {
        blob.extend_from_slice(&ndelta_sha256::sha256(page));
    }
    out.extend_from_slice(&blob);
    out
}

/// The cases with layers: name, base, new.
fn layer_cases() -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let (a, b) = (text(11, 300), text(12, 300));
    let mut a2 = a.clone();
    a2.splice(3000..3000, b"a sentence added to the first entry\n".iter().copied());
    let zip_base = zip(&[("a.txt", &a), ("b.txt", &b)]);
    let zip_new = zip(&[("a.txt", &a2), ("b.txt", &b)]);
    let entries: Vec<(u64, u64)> = (0..300).map(|k| (0x1000 + 8 * k, 0x40_0000 + 16 * k)).collect();
    let shifted: Vec<(u64, u64)> = entries.iter().map(|&(o, a)| (o + 0x40, a + 0x40)).collect();
    let filler = binary(21, 8000);
    #[cfg(feature = "xz")]
    let xz = |plain: &[u8]| {
        let params = ndelta_xz::Params { level: 6, extreme: false, check: ndelta_xz::checks::CRC64, block_size: 0 };
        ndelta_xz::encode(plain, params).unwrap()
    };
    let blob = binary(31, 6000);
    let mut blob2 = blob.clone();
    blob2[3000..3100].copy_from_slice(&binary(32, 100));
    // Entries that did not change, which level 2 leaves compressed (scan flag 256): enough
    // of them that inflating them would be most of the decode.
    let parts: Vec<Vec<u8>> = (0..12).map(|k| prose(60 + k, 3000)).collect();
    let skipped = |first: &[u8]| -> Vec<u8> {
        let entries: Vec<(String, &[u8])> = parts.iter().enumerate().map(|(k, p)| (format!("{k}.txt"), if k == 0 { first } else { &p[..] })).collect();
        zip(&entries.iter().map(|(n, p)| (n.as_str(), *p)).collect::<Vec<_>>())
    };
    let mut first = parts[0].clone();
    first.splice(2000..2000, b"one line more\n".iter().copied());
    let mut cases = vec![
        ("zip", zip_base, zip_new),
        ("zip-skipped", skipped(&parts[0]), skipped(&first)),
        ("gzip", gzip(&a), gzip(&a2)),
        ("elf-relocations", elf(&entries, &filler), elf(&shifted, &filler)),
        ("elf-unwind", elf_unwind(22, 0), elf_unwind(22, 40)),
        ("elf-addends", elf_addends(0, &filler), elf_addends(0x40, &filler)),
        ("elf-call-sites", elf_call_sites(400, 400, 0), elf_call_sites(400, 100, 0)),
        ("macho-call-sites", macho_call_sites(400, 400, 0), macho_call_sites(400, 100, 0)),
        ("macho-unwind", macho_unwind(0), macho_unwind(24)),
        ("pe-unwind", pe_unwind(0), pe_unwind(32)),
        ("base64", base64_doc(&blob, 41), base64_doc(&blob2, 41)),
    ];
    #[cfg(feature = "xz")]
    cases.push(("xz", xz(&a), xz(&a2)));
    #[cfg(feature = "zstd")]
    {
        let zstd = |plain: &[u8]| ndelta_zstd::compress_stream(plain, 3, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        cases.push(("zstd", zstd(&a), zstd(&a2)));
    }
    let pages: Vec<u32> = (0..40).map(|k| 0x1000 * (k + 1)).collect();
    let moved: Vec<u32> = pages.iter().map(|p| p + 0x1000).collect();
    let offsets: Vec<u16> = (0..60).map(|k| 8 * k).collect();
    cases.push(("pe-relocations", pe(&pages, &offsets), pe(&moved, &offsets)));
    let table = binary(51, 2048);
    cases.push(("macho-x64", macho_x64(52, 0, &table), macho_x64(52, 40, &table)));
    cases.push(("elf-arm64", elf_arm64(53, 0, &table), elf_arm64(53, 40, &table)));
    cases.push(("elf-arm64-rela", elf_arm64_rela(53, 0, &table), elf_arm64_rela(53, 40, &table)));
    cases.push(("go-functab", go_elf(54, 0, &table), go_elf(54, 3, &table)));
    cases.push(("macho-signed", macho_signed(55, 24, 0), macho_signed(55, 24, 24)));
    // New code pages: a delta slow enough to decode that level 5 takes the signature filter
    // within its cap (the shifted one keeps the hashes at every level).
    cases.push(("macho-signed-code", macho_signed(55, 24, 0), macho_signed(56, 24, 24)));
    let rows: Vec<Vec<u8>> = (0..64u32).map(|y| (0..64u32).map(|x| ((x * x + y * 3) % 251) as u8).collect()).collect();
    let mut rows2 = rows.clone();
    for r in &mut rows2[20..28] {
        r[10..30].fill(255);
    }
    cases.push(("png", png(64, &rows), png(64, &rows2)));
    cases.push(("pdf", pdf(&a), pdf(&a2)));
    let class12 = include_bytes!("data/DefaultLoggingEventBuilder-2.0.12.class").to_vec();
    let class13 = include_bytes!("data/DefaultLoggingEventBuilder-2.0.13.class").to_vec();
    cases.push(("class", class12.clone(), class13.clone()));
    let jar = |class: &[u8]| zip(&[("org/slf4j/spi/DefaultLoggingEventBuilder.class", class), ("a.txt", &b)]);
    cases.push(("jar", jar(&class12), jar(&class13)));
    let names: Vec<String> = (0..600).map(|i| format!("name{i:05}")).collect();
    let mut more = names.clone();
    for k in [3, 150, 151, 420] {
        more.push(format!("name{k:05}x"));
    }
    more.sort();
    cases.push(("dex", dex(&names, 7), dex(&more, 7)));
    cases
}

/// The cases: name, base, new.
#[cfg(feature = "std")]
fn cases() -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let base = text(1, 700);
    let mut one = base.clone();
    one[5000] = b'#';
    let mut append = base.clone();
    append.extend_from_slice(b"a new last line\n");
    let mut edits = base.clone();
    for at in [800, 4000, 9000, 15000] {
        edits.splice(at..at + 12, b"edited words".iter().copied());
    }
    let mut moved = base[6000..].to_vec();
    moved.extend_from_slice(&base[..6000]);
    moved.extend_from_slice(&text(2, 40));
    let bin = binary(3, 30_000);
    let mut bin_new = bin.clone();
    for k in (0..bin_new.len()).step_by(997) {
        bin_new[k] ^= 0x55;
    }
    bin_new.extend_from_slice(&binary(4, 2000));
    vec![
        ("one-char", base.clone(), one),
        ("append", base.clone(), append),
        ("edits", base.clone(), edits),
        ("moved", base.clone(), moved),
        ("binary", bin, bin_new),
        ("empty-base", Vec::new(), text(5, 60)),
        ("identical", base.clone(), base),
    ]
}

fn packaged() -> bool {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/golden").join(name)
}

/// The stored delta `name`: checked against `delta` (or written, when blessing). In a published
/// crate tarball (`Cargo.toml.orig` present), the excluded golden corpus is skipped while callers
/// still verify round-trip decoding.
fn check(name: &str, delta: &[u8]) -> Vec<u8> {
    if packaged() {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!("skipping golden corpus byte comparisons in golden.rs: tests/data/golden is excluded from packaged crate");
        });
        return delta.to_vec();
    }
    let path = golden(name);
    if std::env::var_os("NDELTA_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, delta).unwrap();
    }
    let stored = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e} (bless with NDELTA_BLESS=1)"));
    assert!(
        stored == delta,
        "{name}: the encoder now writes {} bytes where {} are stored: the format or the encoder's choices changed (if intended: NDELTA_BLESS=1)",
        delta.len(),
        stored.len()
    );
    stored
}

#[cfg(feature = "std")]
#[test]
fn stored_deltas_decode_and_are_written_again() {
    for (name, base, new) in cases() {
        for level in 0..=ndelta::Options::MAX_LEVEL {
            let options = ndelta::Options::level(level).threads(1);
            let delta = ndelta::encode_with(&base, &new, options);
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
            // Decoding with a base it may change (filters in place) leaves the base as it was.
            let mut changeable = base.clone();
            let mut decoded = Vec::new();
            ndelta::decode_stream_mut(&mut changeable, &stored[..], &mut decoded, ndelta::DecodeOptions::default()).unwrap();
            assert_eq!(decoded, new, "{name} level {level}");
            assert!(changeable == base, "{name} level {level}: base changed");
        }
    }
}

#[cfg(all(feature = "containers", feature = "corrections", feature = "base64", feature = "jvm"))]
#[test]
fn stored_layer_deltas_decode_and_are_written_again() {
    for (name, base, new) in layer_cases() {
        // Skipped base streams: level 2 only.
        let levels: &[u8] = if name == "zip-skipped" { &[1, 2, 3, 5] } else { &[1, 3, 5] };
        for &level in levels {
            // The xz layer's level 5 delta, as level 5 writes it where asked (`Options::xz_high`;
            // without, levels 4 and 5 leave xz streams compressed); levels 1 and 3 as they are.
            let options = ndelta::Options::level(level).threads(1).xz_high(name == "xz" && level == 5);
            let delta = ndelta::encode_with(&base, &new, options);
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
        }
    }
}

/// A Go program's level 5 delta without Go's function table (no filter), written before levels
/// above the default took the table too (exec round 77), still decodes.
#[test]
fn stored_go_level5_delta_without_the_table_decodes() {
    if packaged() {
        eprintln!("skipping stored_go_level5_delta_without_the_table_decodes: tests/data/golden is excluded from packaged crate");
        return;
    }
    let (_, base, new) = layer_cases().into_iter().find(|c| c.0 == "go-functab").unwrap();
    let stored = std::fs::read(golden("go-functab-plain-5.delta")).unwrap();
    assert_eq!(ndelta::decode(&base, &stored).unwrap(), new);
}

/// Filters 3 and 9 (DEX before the offset map) are retired: their stored deltas are refused as
/// corrupt, as filters 2 and 4 are (FORMAT.md, filter layer).
#[test]
fn retired_filters_are_refused() {
    if packaged() {
        eprintln!("skipping retired_filters_are_refused: tests/data/golden is excluded from packaged crate");
        return;
    }
    let (_, base, _) = layer_cases().into_iter().find(|c| c.0 == "dex").unwrap();
    for filter in [3u8, 9] {
        let stored = std::fs::read(golden(&format!("dex-filter{filter}-3.delta"))).unwrap();
        assert_eq!(stored[..2], [0x20, filter]);
        assert_eq!(ndelta::decode(&base, &stored), Err(ndelta::Error::UnsupportedVersion), "filter {filter}");
    }
    // Retired ones, and free ones (0, 15) kept for later versions.
    for filter in [2u8, 4, 0, 15] {
        let mut stored = std::fs::read(golden("dex-filter3-3.delta")).unwrap();
        stored[1] = filter;
        assert_eq!(ndelta::decode(&base, &stored), Err(ndelta::Error::UnsupportedVersion), "filter {filter}");
    }
}

/// A DEX delta (filter 10) gives its size and layers without decoding: both skip the maps.
#[cfg(feature = "jvm")]
#[test]
fn dex_deltas_tell_their_size_and_layers() {
    let (_, base, new) = layer_cases().into_iter().find(|c| c.0 == "dex").unwrap();
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(3));
    assert_eq!(delta[..2], [0x20, 10]);
    assert_eq!(ndelta::decoded_len(base.len(), &delta).unwrap(), new.len());
    let (layers, features, back) = ndelta::describe(base.len(), &delta).unwrap();
    assert_eq!(back, 1);
    assert!(layers.iter().any(|l| l.contains("DEX references")), "{layers:?}");
    assert!(features.contains(&"jvm"), "{features:?}");
}

/// Large binary data in segments and through the stream encoder, and large text parsed in
/// windows: the same stored bytes from 1, 2, 4, 8 and 16 threads (the plan is cut for logical
/// jobs, not for the threads), on every platform the tests run on.
#[cfg(feature = "std")]
#[test]
fn stored_large_deltas_decode_and_are_written_again() {
    const STREAM_LIMITS: ndelta::Limits = ndelta::Limits::new()
        .stream_segment_log(19)
        .stream_window(Some(1 << 20));
    let base = binary(51, 3 << 20);
    let mut new = base.clone();
    for at in (10_000..base.len() - 100).step_by(70_000) {
        new.splice(at..at + 10, b"a changed run of bytes".iter().copied());
    }
    let text_base = text(52, 80_000);
    let mut text_new = text_base.clone();
    for at in (5_000..text_base.len() - 100).step_by(40_009) {
        text_new.splice(at..at + 4, b"an edited line\n".iter().copied());
    }
    let mut windowed_ref: Option<Vec<u8>> = None;
    for threads in [1, 2, 4, 8, 16] {
        let options = ndelta::Options::level(3).threads(threads);
        let delta = ndelta::encode_with(&base, &new, options);
        let stored = check("large-segmented-3.delta", &delta);
        assert_eq!(ndelta::decode(&base, &stored).unwrap(), new);
        let mut streamed = Vec::new();
        ndelta::encode_stream(&base, &new[..], new.len() as u64, &mut streamed, options).unwrap();
        let stored = check("large-stream-3.delta", &streamed);
        assert_eq!(ndelta::decode(&base, &stored).unwrap(), new);
        // With a smaller segment/window limit, `encode_stream` takes the real windowed streaming
        // path (not the in-memory shortcut above) and stays byte-identical across thread counts.
        let mut windowed = Vec::new();
        ndelta::encode_stream(
            &base,
            &new[..],
            new.len() as u64,
            &mut windowed,
            options.limits(STREAM_LIMITS),
        )
        .unwrap();
        assert_ne!(windowed, delta, "{threads} threads: streaming must not fall back to in-memory");
        if let Some(first) = &windowed_ref {
            assert_eq!(&windowed, first, "{threads} threads: windowed stream determinism");
        } else {
            assert_eq!(ndelta::decode(&base, &windowed).unwrap(), new);
            let mut back = Vec::new();
            ndelta::decode_stream(&base, &windowed[..], &mut back, ndelta::DecodeOptions::default()).unwrap();
            assert_eq!(back, new);
            windowed_ref = Some(windowed);
        }
        let delta = ndelta::encode_with(&text_base, &text_new, options);
        let stored = check("large-text-3.delta", &delta);
        assert_eq!(ndelta::decode(&text_base, &stored).unwrap(), text_new, "{threads} threads");
    }
}

/// The word layer (levels 5 and 6): new paragraphs of the base's words, alone (many) or tried
/// against the plain delta (a few), and new text with bytes that are code bytes (escaped).
#[cfg(all(feature = "words", feature = "cm"))]
#[test]
fn stored_word_layer_deltas_decode_and_are_written_again() {
    let base = prose(61, 400);
    let mut many = base.clone();
    many.splice(9000..9000, prose(62, 120));
    let mut few = base.clone();
    few.splice(12_000..12_000, prose(63, 30));
    let mut escapes = few.clone();
    escapes.splice(5000..5000, "Größe \u{1}\u{7f} naïve — “quoted” 日本. ".bytes());
    for (name, new) in [("words-alone", many), ("words-tried", few), ("words-escapes", escapes)] {
        for level in [5, 6] {
            let options = ndelta::Options::level(level).threads(1);
            let delta = ndelta::encode_with(&base, &new, options);
            assert_eq!(delta[0], 0xa0, "{name} level {level}: the word layer");
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
            assert_eq!(ndelta::decoded_len(base.len(), &stored).unwrap(), new.len());
            // Without the layer, the plain delta is larger.
            assert!(ndelta::encode_with(&base, &new, options.words(false)).len() > delta.len());
        }
    }
}

#[test]
fn stored_history_deltas_decode_and_are_written_again() {
    let v0 = text(7, 200);
    let mut v1 = v0.clone();
    v1.splice(2000..2010, b"changed!!!".iter().copied());
    let mut theirs = v0.clone();
    theirs.extend_from_slice(&text(8, 30));
    let mut merged = v1.clone();
    merged.extend_from_slice(&text(8, 30));
    let versions = [v0.clone(), v1.clone(), theirs, merged, v0];
    let mut chain = ndelta::Chain::new(ndelta::Options::default().threads(1));
    for (k, v) in versions.iter().enumerate() {
        let delta = chain.push(v);
        let stored = check(&format!("history-{k}.delta"), &delta);
        let history: Vec<ndelta::Version> = versions[..k].iter().map(|d| ndelta::Version::Data(d)).collect();
        assert_eq!(ndelta::decode(&history, &stored).unwrap(), *v, "version {k}");
    }
}
