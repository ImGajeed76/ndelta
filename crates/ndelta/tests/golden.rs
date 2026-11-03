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
    let mut cases = vec![
        ("zip", zip_base, zip_new),
        ("gzip", gzip(&a), gzip(&a2)),
        ("elf-relocations", elf(&entries, &filler), elf(&shifted, &filler)),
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
    cases
}

/// The cases: name, base, new.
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

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/golden").join(name)
}

/// The stored delta `name`: checked against `delta` (or written, when blessing).
fn check(name: &str, delta: &[u8]) -> Vec<u8> {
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

#[test]
fn stored_deltas_decode_and_are_written_again() {
    for (name, base, new) in cases() {
        for level in 0..=ndelta::Options::MAX_LEVEL {
            let options = ndelta::Options::level(level).threads(1);
            let delta = ndelta::encode_with(&base, &new, options);
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
        }
    }
}

#[test]
fn stored_layer_deltas_decode_and_are_written_again() {
    for (name, base, new) in layer_cases() {
        for level in [1, 3, 5] {
            let options = ndelta::Options::level(level).threads(1);
            let delta = ndelta::encode_with(&base, &new, options);
            let stored = check(&format!("{name}-{level}.delta"), &delta);
            assert_eq!(ndelta::decode(&base, &stored).unwrap(), new, "{name} level {level}");
        }
    }
}

/// Large binary data in segments (four threads) and through the stream encoder.
#[test]
fn stored_large_deltas_decode_and_are_written_again() {
    let base = binary(51, 3 << 20);
    let mut new = base.clone();
    for at in (10_000..base.len() - 100).step_by(70_000) {
        new.splice(at..at + 10, b"a changed run of bytes".iter().copied());
    }
    let options = ndelta::Options::level(3).threads(4);
    let delta = ndelta::encode_with(&base, &new, options);
    let stored = check("large-segmented-3.delta", &delta);
    assert_eq!(ndelta::decode(&base, &stored).unwrap(), new);
    let mut streamed = Vec::new();
    ndelta::encode_stream(&base, &new[..], new.len() as u64, &mut streamed, options).unwrap();
    let stored = check("large-stream-3.delta", &streamed);
    assert_eq!(ndelta::decode(&base, &stored).unwrap(), new);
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
