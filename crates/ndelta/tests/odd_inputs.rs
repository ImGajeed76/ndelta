//! Valid but odd inputs the encoder must code into deltas that decode (release review 2): layers
//! nested the way the layer grammar refuses, PNG streams whose first chunk is too short to hold
//! the zlib header. Each is coded at the levels that take the layer and decoded back.

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn gzip(plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(plain, 6));
    out.extend_from_slice(&crc32(plain).to_le_bytes());
    out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    out
}

fn base64(data: &[u8]) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] } else { b'=' });
        }
    }
    out
}

/// Words with spaces and line ends, from `seed`.
fn text(seed: u64, len: usize) -> Vec<u8> {
    const WORDS: [&str; 12] = ["alpha", "beta", "function", "return", "module", "buffer", "stream", "offset", "symbol", "header", "table", "value"];
    let (mut s, mut out) = (seed, Vec::with_capacity(len + 16));
    while out.len() < len {
        s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        out.extend_from_slice(WORDS[(s >> 32) as usize % WORDS.len()].as_bytes());
        out.push(if (s >> 24).trailing_zeros() >= 3 { b'\n' } else { b' ' });
    }
    out.truncate(len);
    out
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed;
    (0..len)
        .map(|_| {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (s >> 56) as u8
        })
        .collect()
}

/// `delta` of `new` decodes to `new` against `base` (both `encode_with` and `encode_with_mut`).
fn round_trip(base: &[u8], new: &[u8], options: ndelta::Options, what: &str) {
    let delta = ndelta::encode_with(base, new, options);
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new.len()), "{what}: decoded_len");
    let back = ndelta::decode(base, &delta).unwrap_or_else(|e| panic!("{what}: decode failed: {e:?}"));
    assert_eq!(back.len(), new.len(), "{what}: decoded length");
    if let Some(at) = back.iter().zip(new).position(|(a, b)| a != b) {
        panic!("{what}: differs at byte {at}: got {:02x}, want {:02x}", back[at], new[at]);
    }
    let (mut bm, mut nm) = (base.to_vec(), new.to_vec());
    let delta_mut = ndelta::encode_with_mut(&mut bm, &mut nm, options);
    assert!(bm == base && nm == new, "{what}: encode_with_mut altered input");
    assert_eq!(delta_mut.len(), delta.len(), "{what}: encode_with_mut length");
    assert!(delta_mut == delta, "{what}: encode_with_mut differs from encode_with");
}

/// A little-endian ELF64 executable with `.eh_frame` and `.gcc_except_table`: one LSDA whose
/// call-site table is `table` (ULEB128 rows), and `tail` after the section headers.
fn elf(table: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    out[16..18].copy_from_slice(&2u16.to_le_bytes());
    out[18..20].copy_from_slice(&62u16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[58..60].copy_from_slice(&64u16.to_le_bytes());
    out[60..62].copy_from_slice(&4u16.to_le_bytes());
    out[62..64].copy_from_slice(&1u16.to_le_bytes());
    let names = b"\0.shstrtab\0.eh_frame\0.gcc_except_table\0";
    let names_at = out.len();
    out.extend_from_slice(names);
    // The LSDA: no landing pad start or types, call sites as ULEB128.
    let except_at = out.len();
    out.extend_from_slice(&[0xff, 0xff, 0x01, table.len() as u8]);
    out.extend_from_slice(table);
    let except_len = out.len() - except_at;
    // A CIE with augmentation "zL" (LSDA as an absolute u32), and one FDE pointing at the LSDA.
    let frames_at = out.len();
    let cie = [0, 0, 0, 0, 1, b'z', b'L', 0, 1, 1, 16, 1, 0x03];
    out.extend_from_slice(&(cie.len() as u32).to_le_bytes());
    out.extend_from_slice(&cie);
    let mut fde = ((out.len() - frames_at + 4) as u32).to_le_bytes().to_vec();
    fde.extend_from_slice(&0u64.to_le_bytes());
    fde.extend_from_slice(&16u64.to_le_bytes());
    fde.push(4);
    fde.extend_from_slice(&0x2000u32.to_le_bytes());
    out.extend_from_slice(&(fde.len() as u32).to_le_bytes());
    out.extend_from_slice(&fde);
    let frames_len = out.len() - frames_at;
    let headers = out.len() as u64;
    out[40..48].copy_from_slice(&headers.to_le_bytes());
    for (name, kind, addr, at, len) in [(0u32, 0u32, 0u64, 0, 0), (1, 3, 0, names_at, names.len()), (11, 1, 0x1000, frames_at, frames_len), (21, 1, 0x2000, except_at, except_len)] {
        let mut h = [0u8; 64];
        h[..4].copy_from_slice(&name.to_le_bytes());
        h[4..8].copy_from_slice(&kind.to_le_bytes());
        h[16..24].copy_from_slice(&addr.to_le_bytes());
        h[24..32].copy_from_slice(&(at as u64).to_le_bytes());
        h[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        out.extend_from_slice(&h);
    }
    out.extend_from_slice(tail);
    out
}

fn png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let at = out.len();
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[at..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// A grey PNG one row high of `pixels`, its zlib stream in two IDAT chunks, `first` bytes in
/// the first.
fn png(pixels: &[u8], first: usize) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = (pixels.len() as u32).to_be_bytes().to_vec();
    header.extend_from_slice(&[0, 0, 0, 1, 8, 0, 0, 0, 0]);
    png_chunk(&mut out, *b"IHDR", &header);
    let mut row = vec![0];
    row.extend_from_slice(pixels);
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&row, 6);
    png_chunk(&mut out, *b"IDAT", &z[..first]);
    png_chunk(&mut out, *b"IDAT", &z[first..]);
    png_chunk(&mut out, *b"IEND", &[]);
    out
}

/// The call-site layer's inner delta, of the program with its tables zeroed, with a second
/// layer below it: zeroed 4-byte tables read as tables again inside a container or base64 layer
/// below (release review 2, finding 1). The encoder wrote the second layer, which the grammar
/// refuses: the delta did not decode.
#[test]
fn call_sites_are_not_coded_twice() {
    let payload = text(10, 4096);
    let mut edited = payload.clone();
    edited[500] ^= 1;
    round_trip(&elf(&[1, 2, 3, 4], &gzip(&payload)), &elf(&[1, 2, 3, 5], &gzip(&edited)), ndelta::Options::default(), "gzip");
    let bytes = noise(20, 6000);
    let mut edited = bytes.clone();
    edited[200] ^= 0xff;
    let run = |b: &[u8]| [&b"\n"[..], &base64(b), b"\n"].concat();
    round_trip(&elf(&[1, 2, 3, 4], &run(&bytes)), &elf(&[1, 2, 3, 5], &run(&edited)), ndelta::Options::default(), "base64");
}

/// Programs with call-site tables and an embedded stream (gzip, base64, a PNG, a second program
/// with its own tables), the tables and the stream edited or not, at every level from the one
/// taking the call-site layer, the layers forced on at level 1 too.
#[test]
fn programs_with_embedded_streams_round_trip() {
    type Tail<'a> = (&'static str, &'a dyn Fn(bool) -> Vec<u8>);
    let pixels = text(30, 3000);
    let bytes = noise(31, 5000);
    let inner_program = |t: &[u8]| elf(t, &text(32, 1500));
    let tails: [Tail<'_>; 5] = [
        ("none", &|_| Vec::new()),
        ("gzip", &|e| gzip(&[&pixels[..], if e { b"x" } else { b"" }].concat())),
        ("base64", &|e| [&b"\n"[..], &base64(&[&bytes[..], if e { b"x" } else { b"" }].concat()), b"\n"].concat()),
        ("png", &|e| png(&[&pixels[..], if e { b"x" } else { b"" }].concat(), 0)),
        ("program", &|e| gzip(&inner_program(if e { &[1, 2, 3, 6] } else { &[1, 2, 3, 4] }))),
    ];
    let tables: [(&[u8], &[u8]); 3] = [(&[1, 2, 3, 4], &[1, 2, 3, 5]), (&[1, 2, 3, 4, 9, 8, 7, 6], &[1, 2, 3, 4, 9, 8, 7, 5]), (&[1, 2, 3, 4], &[1, 2, 3, 4])];
    for (name, tail) in tails {
        for (k, &(old, new)) in tables.iter().enumerate() {
            for edit in [false, true] {
                let (base, new) = (elf(old, &tail(false)), elf(new, &tail(edit)));
                for level in 3..=6 {
                    round_trip(&base, &new, ndelta::Options::level(level), &format!("{name} table {k} edit {edit} level {level}"));
                }
                let forced = ndelta::Options::level(1).call_sites(true).containers(true).base64(true).codesign(true);
                round_trip(&base, &new, forced, &format!("{name} table {k} edit {edit} forced"));
            }
        }
    }
}

/// A PNG whose first IDAT chunk holds 0 or 1 bytes, its zlib header running into the next chunk:
/// the container scan took it, the skip list's candidates did not, so a skip list could miss
/// it, count none, or leave encoder and decoder different expanded bases (release review 2,
/// finding 2). Three PNGs with first chunks of 0, 1, 2 or 40 bytes, each edited or not, at the
/// levels taking containers.
#[test]
fn pngs_with_short_first_chunks_round_trip() {
    let pixels: Vec<Vec<u8>> = (0..3).map(|k| text(40 + k, [4000, 4000, 2000][k as usize])).collect();
    for firsts in [[0, 40, 40], [40, 0, 40], [1, 40, 40], [0, 1, 40], [0, 0, 0], [2, 1, 0], [40, 40, 1]] {
        for edits in 0..8 {
            let file = |edited: bool| -> Vec<u8> {
                (0..3)
                    .flat_map(|k| {
                        let mut p = pixels[k].clone();
                        if edited && edits >> k & 1 == 1 {
                            p[100] ^= 1;
                        }
                        png(&p, firsts[k])
                    })
                    .collect()
            };
            let (base, new) = (file(false), file(true));
            for level in [2, 3, 5] {
                round_trip(&base, &new, ndelta::Options::level(level), &format!("firsts {firsts:?} edits {edits:03b} level {level}"));
            }
        }
    }
}
