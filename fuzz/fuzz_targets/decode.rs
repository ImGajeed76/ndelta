#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "oracle.rs"]
mod oracle;
use std::sync::OnceLock;

/// A base holding a gzip member, so that container deltas expand it.
/// A base holding an xz stream (`xz -1`), so that version 2 container deltas expand it.
fn xz_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let text: Vec<u8> = b"let y = x + 1;\n".iter().copied().cycle().take(8192).collect();
        let params = ndelta_xz::Params { level: 1, extreme: false, check: ndelta_xz::checks::CRC32, block_size: 0 };
        ndelta_xz::encode(&text, params).unwrap()
    })
}

/// A PNG whose zlib stream spans IDAT chunks of 1 KB, so that PNG container deltas expand it.
fn png_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut x = 1u32;
        let rows: Vec<u8> = (0..16384)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                b"0123456789abcdef"[(x >> 28) as usize]
            })
            .collect();
        let crc = |data: &[u8]| {
            let mut c = u32::MAX;
            for &b in data {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            !c
        };
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        for part in miniz_oxide::deflate::compress_to_vec_zlib(&rows, 6).chunks(1024) {
            out.extend_from_slice(&u32::try_from(part.len()).unwrap_or(0).to_be_bytes());
            let typed = [b"IDAT".as_slice(), part].concat();
            out.extend_from_slice(&typed);
            out.extend_from_slice(&crc(&typed).to_be_bytes());
        }
        out.extend_from_slice(b"\0\0\0\0IEND\xaeB`\x82");
        if let Some(path) = std::env::var_os("PNG_BASE") {
            let _ = std::fs::write(path, &out);
        }
        out
    })
}

fn gzip_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let text: Vec<u8> = b"fn main() { let x = 1; }\n"
            .iter()
            .copied()
            .cycle()
            .take(4096)
            .collect();
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&text, 6));
        out.extend_from_slice(&[0; 8]);
        out
    })
}

/// An ARM64 base: an ELF header for the machine, then branches, ADRP and ADD pairs and other
/// instruction words.
fn arm64_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut base = vec![0u8; 64];
        base[..6].copy_from_slice(b"\x7fELF\x02\x01");
        base[18] = 183;
        for i in 0u32..2048 {
            let word = match i % 6 {
                0 => 0x9400_0000 | ((i * 37) & 0x03ff_ffff),
                1 => 0x9000_0000 | ((i & 3) << 29) | (((i * 5) & 0x7ffff) << 5) | 3,
                2 => 0x9100_0000 | ((i * 8 & 0xfff) << 10) | (3 << 5) | 3,
                3 => 0x5400_0000 | (((i * 11) & 0x7ffff) << 5),
                _ => 0x8b00_0000 | (i.wrapping_mul(0x9e37) & 0x00ff_ffff),
            };
            base.extend_from_slice(&word.to_le_bytes());
        }
        base
    })
}

/// [`arm64_base`] with a program header that makes all of it executable code, for the
/// ARM64 filter (`0x33` deltas).
fn arm64_exec_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut base = arm64_base().to_vec();
        let mut header = vec![0u8; 64];
        header[..8].copy_from_slice(&1u32.to_le_bytes().repeat(2));
        header[4] = 5;
        header[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        base.splice(64..64, header);
        base[0x20] = 64;
        base[0x36] = 56;
        base[0x38] = 1;
        base
    })
}

/// An x86-64 Windows image with an exception table, for the `.pdata` filter.
fn pe_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut data = vec![0u8; 0x400];
        data[..2].copy_from_slice(b"MZ");
        data[0x3c] = 0x40;
        data[0x40..0x44].copy_from_slice(b"PE\0\0");
        data[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        data[0x46] = 1;
        data[0x54] = 0xf0;
        data[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
        data[0x58 + 108] = 16;
        data[0x58 + 136..0x58 + 140].copy_from_slice(&0x1000u32.to_le_bytes());
        data[0x58 + 140..0x58 + 144].copy_from_slice(&(512u32 * 12).to_le_bytes());
        let section = 0x58 + 0xf0;
        for (k, v) in [512u32 * 12, 0x1000, 512 * 12, 0x400].iter().enumerate() {
            data[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        for k in 0..512u32 {
            let start = 0x2000 + 0x40 * k;
            data.extend([start, start + 0x30, 0x9000 + 8 * k].iter().flat_map(|v| v.to_le_bytes()));
        }
        data
    })
}

/// A small DEX file: 40 names, a type, field and method per name, one proto and one class
/// whose methods reference them, for the DEX maps of the filter layer.
fn dex_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        const N: usize = 40;
        let (str_off, type_off) = (0x70, 0x70 + 4 * N);
        let (proto_off, field_off) = (type_off + 4 * N, type_off + 4 * N + 12);
        let (method_off, class_off) = (field_off + 8 * N, field_off + 16 * N);
        let mut d = vec![0u8; class_off + 32];
        d[..8].copy_from_slice(b"dex\n035\0");
        let put = |d: &mut Vec<u8>, at: usize, v: usize| {
            d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        };
        let tables = [(N, str_off), (N, type_off), (1, proto_off), (N, field_off), (N, method_off), (1, class_off)];
        for (k, (count, off)) in tables.into_iter().enumerate() {
            put(&mut d, 0x38 + 8 * k, count);
            put(&mut d, 0x3c + 8 * k, off);
        }
        for i in 0..N {
            let at = d.len();
            put(&mut d, str_off + 4 * i, at);
            d.extend_from_slice(format!("\x06name{i:02}\0").as_bytes());
            put(&mut d, type_off + 4 * i, i);
            d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
            put(&mut d, field_off + 8 * i + 4, i);
            d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
            put(&mut d, method_off + 8 * i + 4, i);
        }
        while d.len() % 4 != 0 {
            d.push(0);
        }
        let code = d.len();
        d.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0]);
        for unit in [0x001au16, 3, 0x0022, 7, 0x0152, 11, 0x106e, 13, 0, 0x000e] {
            d.extend_from_slice(&unit.to_le_bytes());
        }
        let class_data = d.len();
        put(&mut d, class_off + 24, class_data);
        d.extend_from_slice(&[0, 0, 1, 0, 0, 1]);
        d.push((code & 0x7f) as u8 | 0x80);
        d.push((code >> 7) as u8);
        d
    })
}

/// [`dex_base`] deflated in a zip entry (an APK), for DEX maps in the container layer
/// (filter 4).
fn zip_dex_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let dex = dex_base();
        let data = miniz_oxide::deflate::compress_to_vec(dex, 6);
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(dex.len() as u32).to_le_bytes());
        out.extend_from_slice(&11u16.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(b"classes.dex");
        out.extend_from_slice(&data);
        out
    })
}

/// A little-endian ELF64 file with a RELA table of 128 entries, for the relocation filter.
fn rela_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut d = vec![0u8; 0x100];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        for k in 0..128u64 {
            d.extend([0x4000 + 8 * k, 8, 0x1000 + (k * 0x9e37 & 0xfff)].iter().flat_map(|v| v.to_le_bytes()));
        }
        let shoff = d.len() as u64;
        d[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        d[0x3a] = 0x40;
        d[0x3c] = 2;
        let mut header = [0u8; 0x80];
        header[0x44] = 4;
        header[0x58..0x60].copy_from_slice(&0x100u64.to_le_bytes());
        header[0x60..0x68].copy_from_slice(&(128u64 * 24).to_le_bytes());
        header[0x78] = 24;
        d.extend_from_slice(&header);
        d
    })
}

/// A PE32+ image with base relocations (100 blocks of 20 entries), for filter 7.
fn pe_reloc_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut table = Vec::new();
        for k in 0..100u32 {
            table.extend([0x10_0000 + 0x1000 * k, 48].iter().flat_map(|v| v.to_le_bytes()));
            table.extend((0..20u16).flat_map(|o| (0xa000 | (o * 0x48 + k as u16 % 8)).to_le_bytes()));
        }
        let mut d = vec![0u8; 0x400];
        d[..2].copy_from_slice(b"MZ");
        d[0x3c] = 0x40;
        d[0x40..0x44].copy_from_slice(b"PE\0\0");
        d[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        d[0x46] = 1;
        d[0x54] = 0xf0;
        d[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
        d[0x58 + 108] = 16;
        let size = table.len() as u32;
        d[0x58 + 152..0x58 + 156].copy_from_slice(&0x1000u32.to_le_bytes());
        d[0x58 + 156..0x58 + 160].copy_from_slice(&size.to_le_bytes());
        let section = 0x58 + 0xf0;
        for (k, v) in [size, 0x1000, size, 0x400].iter().enumerate() {
            d[section + 8 + 4 * k..section + 12 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&table);
        d
    })
}

/// A Go 1.20+ ELF image's function table of 200 functions, for filter 16.
fn go_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let n = 200u32;
        let mut d = vec![0u8; 64];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        d[16] = 2;
        d.extend_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
        for v in [u64::from(n), 1, 0x40_1000, 72, 72, 72, 72, 72] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        let mut body = Vec::new();
        for k in 0..n {
            let (code, pc) = (96 * k + 32 * (k * k % 7), 30 * k);
            d.extend([code, 8 * (n + 1) + 44 * k].iter().flat_map(|v| v.to_le_bytes()));
            let fields = [code, 20 * k, 8, 0, pc, pc + 10, pc + 20, 0, 0, k * 7 % 500, 0];
            body.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
        }
        d.extend([96 * n, 0].iter().flat_map(|v| v.to_le_bytes()));
        d.extend_from_slice(&body);
        d
    })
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

/// A little-endian ELF64 file with exception records for 64 functions (`.eh_frame` FDEs naming
/// LSDAs of three call sites in `.gcc_except_table`), for filter 14.
fn call_sites_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| elf_call_sites(64, 64, 0))
}

/// The same exception records in a thin x86-64 Mach-O image, for filter 14.
fn macho_call_sites_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| macho_call_sites(64, 64, 0))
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

/// An x86-64 ELF64 file whose RELA table's 128 RELATIVE entries hold their addends in their
/// words too (a writable section after the table), for filters 6 and 11 with the addends.
fn addends_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let (table, n) = (0x100usize, 128usize);
        let words = table + 24 * n;
        let addr = 0x20_0000 + words as u64;
        let mut d = vec![0u8; table];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        d[0x12] = 62;
        for k in 0..n as u64 {
            d.extend([addr + 8 * k, 8, 0x40_0000 + 16 * k].iter().flat_map(|v| v.to_le_bytes()));
        }
        d.extend((0..n as u64).flat_map(|k| (0x40_0000 + 16 * k).to_le_bytes()));
        let shoff = d.len();
        d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        d[0x3a..0x3e].copy_from_slice(&[0x40, 0, 3, 0]);
        d.extend_from_slice(&[0u8; 0x40]);
        for fields in [[4, 0, 0, table as u64, 24 * n as u64, 24], [1, 3, addr, words as u64, 8 * n as u64, 0]] {
            let mut header = [0u8; 0x40];
            header[4] = fields[0] as u8;
            for (k, at) in [(1, 8), (2, 0x10), (3, 0x18), (4, 0x20), (5, 0x38)] {
                header[at..at + 8].copy_from_slice(&fields[k].to_le_bytes());
            }
            d.extend_from_slice(&header);
        }
        d
    })
}

/// A little-endian ELF64 file with unwind tables for 128 functions (`.eh_frame_hdr`,
/// `.eh_frame` with one CIE, the section names and headers), for filter 11.
fn unwind_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let (n, hdr) = (128u32, 0x40usize);
        let frames = hdr + 12 + 8 * n as usize;
        let addr = |at: usize| 0x40_0000 + at as u32;
        let mut d = vec![0u8; frames];
        d[..6].copy_from_slice(b"\x7fELF\x02\x01");
        d.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1, 0x1b, 0, 0, 0]);
        let mut table = Vec::new();
        for k in 0..n {
            let (begin, length) = (0x1000 + 64 * k + 8 * (k * k % 5), 40 + k * 37 % 23);
            let at = d.len();
            table.push([begin.wrapping_sub(addr(hdr)), addr(at).wrapping_sub(addr(hdr))]);
            let fields = [24, (at + 4 - frames) as u32, begin.wrapping_sub(addr(at + 8)), length];
            d.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
            d.extend_from_slice(&[0, 0x41, 0x0e, 0x10, 0x86, 0x02, 0x43, 0x0d, 0x06, 0, 0, 0]);
        }
        d.extend_from_slice(&[0; 4]);
        d[hdr..hdr + 4].copy_from_slice(&[1, 0x1b, 3, 0x3b]);
        d[hdr + 4..hdr + 8].copy_from_slice(&((frames - hdr - 4) as u32).to_le_bytes());
        d[hdr + 8..hdr + 12].copy_from_slice(&n.to_le_bytes());
        for (k, entry) in table.iter().enumerate() {
            d[hdr + 12 + 8 * k..hdr + 20 + 8 * k].copy_from_slice(&[entry[0].to_le_bytes(), entry[1].to_le_bytes()].concat());
        }
        let names = d.len();
        d.extend_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0.shstrtab\0");
        let shoff = d.len();
        d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
        d[0x3a..0x40].copy_from_slice(&[0x40, 0, 4, 0, 3, 0]);
        d.extend_from_slice(&[0u8; 0x40]);
        for (name, start, end, kind) in [(1u32, hdr, frames, 1u32), (15, frames, names, 1), (25, names, shoff, 3)] {
            let mut header = [0u8; 0x40];
            header[..8].copy_from_slice(&[name.to_le_bytes(), kind.to_le_bytes()].concat());
            let fields = [u64::from(addr(start)), start as u64, (end - start) as u64];
            header[0x10..0x28].copy_from_slice(&fields.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
            d.extend_from_slice(&header);
        }
        d
    })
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

/// [`macho_unwind`] unshifted, for filter 12.
fn macho_unwind_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| macho_unwind(0))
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

/// [`pe_unwind`] unshifted, for filter 13.
fn pe_unwind_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| pe_unwind(0))
}

/// Prose of a few hundred words, each used many times: a dictionary with one- and two-byte
/// codes for the word layer (`0xA0` deltas).
fn prose_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let syllables = ["ka", "lo", "mi", "ren", "dor", "sa", "vel", "tum", "ri", "on", "pa", "ste"];
        let mut x = 7u32;
        let mut out = Vec::new();
        for k in 0..6000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let r = (x >> 16) as usize % 600;
            for j in 0..2 + r % 2 {
                out.extend_from_slice(syllables[(r * 7 + j * 5 + r / 12) % syllables.len()].as_bytes());
            }
            out.extend_from_slice(if k % 12 == 11 { b".\n" } else { b" " });
        }
        out
    })
}

/// Decoding against a base the decoder may change must agree with decoding against a copy,
/// and leave the base as it was.
fn check_in_place(base: &[u8], data: &[u8]) {
    let opts = ndelta::DecodeOptions::default().max_output(1 << 24).max_memory(Some(32 << 20));
    if let Ok(whole) = ndelta::decode_with(base, data, opts) {
        let mut owned = base.to_vec();
        let mut out = Vec::new();
        ndelta::decode_stream_mut(&mut owned, data, &mut out, opts).unwrap();
        assert!(out == whole, "decode_stream_mut differs");
        assert!(owned == base, "decode_stream_mut changed the base");
    }
}

// Arbitrary bytes as a delta against fixed bases: decoding must return, never panic (the hook
// stays quiet; a panic still fails the run).
fuzz_target!(|data: &[u8]| {
    static QUIET: OnceLock<()> = OnceLock::new();
    QUIET.get_or_init(|| std::panic::set_hook(Box::new(|_| {})));
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    // The streaming decoder (the CLI's path) must agree with the in-memory one, under the same
    // limit: unlimited, a delta of a few bytes may ask for gigabytes of room (by design; 68 bytes
    // asked for 9.6 GB, regress/decode/oom-f01feff7...).
    let opts = ndelta::DecodeOptions::default()
        .max_output(1 << 24)
        .max_memory(Some(32 << 20))
        .xz_memory(Some(16 << 20));
    match ndelta::decode_with(&base, data, opts) {
        Ok(whole) => {
            let mut streamed = Vec::new();
            ndelta::decode_stream(&base, data, &mut streamed, opts).unwrap();
            assert!(streamed == whole, "decode_stream differs");
        }
        Err(ndelta::Error::TooLarge) => {}
        Err(_) => assert!(ndelta::decode_stream(&base, data, std::io::sink(), opts).is_err()),
    }
    // Without a memory limit (the CLI's default) on two threads, the output at most 16 MiB, and
    // where the delta declares at most that, with no limit at all: memory linear in the inputs, no
    // allocation past what a 32-bit `Vec` holds, the same result (C21: hostile deltas were fuzzed
    // only under memory limits).
    let free = |base: &[u8]| {
        let sizes = (base.len(), data.len(), 1 << 24);
        let capped = ndelta::DecodeOptions::default().max_output(1 << 24).threads(2);
        let r = oracle::unlimited("decode, no memory limit", 2, sizes, || ndelta::decode_with(base, data, capped));
        if ndelta::decoded_len(base.len(), data).is_ok_and(|len| len <= 1 << 24) {
            let open = oracle::unlimited("decode, no limit", 2, sizes, || ndelta::decode_with(base, data, ndelta::DecodeOptions::default().threads(2)));
            assert!(r.is_err() || open == r, "no limit and an output limit differ");
        }
    };
    free(&base);
    free(b"");
    let tight = ndelta::DecodeOptions::default()
        .max_output(1 << 20)
        .max_memory(Some(256 << 10))
        .xz_memory(Some(1 << 20))
        .threads(2);
    // Within the memory contract on one thread and on two, and the same result (the bases'
    // streams expand to less than 4 MiB).
    let bounded = |base: &[u8]| {
        let sizes = (base.len(), 4 << 20, data.len(), 1 << 20);
        let one = oracle::within("decode", (256 << 10, 1), sizes, || ndelta::decode_with(base, data, tight.threads(1)));
        let two = oracle::within("decode", (256 << 10, 2), sizes, || ndelta::decode_with(base, data, tight));
        assert!(one == two, "tight limits: 1 and 2 threads differ");
    };
    bounded(&base);
    if let Ok(whole) = ndelta::decode_with(&base, data, tight) {
        let mut streamed = Vec::new();
        ndelta::decode_stream(&base, data, &mut streamed, tight).unwrap();
        assert!(streamed == whole, "tight decode_stream differs");
    }
    bounded(b"");
    let _ = ndelta::decode_with(b"", data, opts);
    let _ = ndelta::decode_with(gzip_base(), data, opts);
    bounded(gzip_base());
    free(gzip_base());
    let _ = ndelta::decode_with(png_base(), data, opts);
    bounded(png_base());
    bounded(xz_base());
    let _ = ndelta::decode_with(arm64_base(), data, opts);
    check_in_place(arm64_exec_base(), data);
    check_in_place(pe_base(), data);
    check_in_place(rela_base(), data);
    check_in_place(pe_reloc_base(), data);
    check_in_place(go_base(), data);
    check_in_place(unwind_base(), data);
    check_in_place(addends_base(), data);
    check_in_place(call_sites_base(), data);
    bounded(call_sites_base());
    check_in_place(macho_call_sites_base(), data);
    check_in_place(macho_unwind_base(), data);
    check_in_place(pe_unwind_base(), data);
    let _ = ndelta::decode_with(dex_base(), data, opts);
    free(dex_base());
    let _ = ndelta::decode_with(zip_dex_base(), data, opts);
    free(zip_dex_base());
    // A zip of eight deflated entries and a stored one full of gzip signatures whose names end
    // only after it: skip lists (container scan flag 256) name its candidates (seeds `skips-*`,
    // made against it).
    let _ = ndelta::decode_with(include_bytes!("../bases/skips.zip"), data, opts);
    free(include_bytes!("../bases/skips.zip"));
    let _ = ndelta::decode_with(prose_base(), data, opts);
    // A TrueType font (the font layer's v2 glyph maps: seeds fuzz/corpus/decode/font-v2-*).
    let font = include_bytes!("../../crates/ndelta/tests/data/golden/font-v2-base.ttf");
    let _ = ndelta::decode_with(font, data, opts);
    bounded(font);
    free(font);
});
