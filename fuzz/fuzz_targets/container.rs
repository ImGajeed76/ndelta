#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "oracle.rs"]
mod oracle;

fn crc32(data: &[u8]) -> u32 {
    let mut c = u32::MAX;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

/// Raw deflate data of `plain`: levels 0-9 by miniz_oxide, from 10 on by zlib's settings
/// (`ndelta_deflate::zlib`, level and memory level from the value; Chromium's, both hashes,
/// in place of memory level 8), from 64 on by GNU gzip's (also `--rsyncable`, both kinds).
fn deflate(plain: &[u8], level: u8) -> Vec<u8> {
    use ndelta_deflate::zlib::{Settings, Strategy, Tool};
    if level < 10 {
        return miniz_oxide::deflate::compress_to_vec(plain, level);
    }
    let tool = [Tool::Zlib, Tool::Gzip, Tool::GzipRsyncable, Tool::GzipRsyncable8K][usize::from(level / 64)];
    let settings = if tool == Tool::Zlib {
        let mem_level = 1 + (level / 9) % 9;
        Settings {
            level: 1 + level % 9,
            mem_level,
            window_bits: 9 + level % 7,
            strategy: Strategy::ALL[usize::from(level) % 5],
            tool: match (mem_level, level % 3) {
                (8, 1) => Tool::Chromium,
                (8, 2) => Tool::ChromiumCrc,
                _ => tool,
            },
        }
    } else {
        Settings { level: 1 + level % 9, mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool }
    };
    ndelta_deflate::zlib::deflate(plain, settings)
}

/// A PNG's IDAT chunks of `chunk` bytes holding the zlib stream of `plain` (a wrong CRC in
/// the second chunk when `bad`).
fn png(plain: &[u8], level: u8, first: usize, chunk: usize, bad: bool) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let zlib = if level >= 10 {
        let mut z = vec![0x78, 0x9c];
        z.extend_from_slice(&deflate(plain, level));
        z.extend_from_slice(&adler32(plain).to_be_bytes());
        z
    } else {
        miniz_oxide::deflate::compress_to_vec_zlib(plain, level)
    };
    let split = first.min(zlib.len());
    let parts = (first < 3)
        .then_some(&zlib[..split])
        .into_iter()
        .chain(zlib[if first < 3 { split } else { 0 }..].chunks(chunk.max(1)));
    for (k, part) in parts.enumerate() {
        out.extend_from_slice(&u32::try_from(part.len()).unwrap_or(0).to_be_bytes());
        let typed = [b"IDAT".as_slice(), part].concat();
        out.extend_from_slice(&typed);
        let crc = crc32(&typed) ^ u32::from(bad && k == 1);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    out.extend_from_slice(b"\0\0\0\0IEND\xaeB`\x82");
    out
}

/// A gzip member of `plain`, or a zip local entry when `zip`, at a compression level; a PNG
/// when `kind` says so.
fn wrap(plain: &[u8], level: u8, zip: bool, kind: u8) -> Vec<u8> {
    if kind & 2 != 0 {
        return png(plain, level, usize::from(kind >> 5), 1 + usize::from((kind >> 2) & 7) * 61, kind & 0x0c == 0x0c);
    }
    let data = deflate(plain, level);
    if zip {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&u32::try_from(plain.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&[5, 0, 0, 0]);
        out.extend_from_slice(b"a.txt");
        out.extend_from_slice(&data);
        out
    } else {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&data);
        out.extend_from_slice(&[0; 8]);
        out
    }
}

// The first bytes choose the compression levels, the container kind (gzip, zip or PNG) and an
// edit of the plain text; the rest is the base's plain text (repeated to give the compressor
// matches). Every level must give back exactly the new container.
fuzz_target!(|data: &[u8]| {
    let [a, b, kind, at, len, rest @ ..] = data else { return };
    if rest.is_empty() {
        return;
    }
    let old: Vec<u8> = rest.iter().copied().cycle().take(rest.len() * 8).collect();
    let mut new = old.clone();
    let at = usize::from(*at) * new.len() / 256;
    let end = (at + usize::from(*len)).min(new.len());
    new.splice(at..end, rest.iter().rev().copied().take(usize::from(*len) / 2));
    let zip = kind & 1 == 1;
    // Levels 10 and up: streams zlib's settings rebuild.
    let base = [wrap(&old, a % 100, zip, *kind), b"x".repeat(usize::from(kind >> 4))].concat();
    let target = [wrap(&new, b % 100, zip, *kind), b"tail".to_vec()].concat();
    for level in [1, 3, 5] {
        let delta = ndelta::encode_with(&base, &target, ndelta::Options::level(level).threads(2));
        // The scan reads each IDAT chunk of the base a bounded number of times (linear in it).
        ndelta::reset_idat_steps();
        assert_eq!(
            ndelta::decode(&base, &delta).as_deref(),
            Ok(target.as_slice()),
            "level {level}"
        );
        let steps = ndelta::take_idat_steps();
        assert!(steps <= 2 * base.len() + 16, "level {level}: {steps} IDAT steps for a base of {}", base.len());
        // Under tight memory limits: the same result on 1 and 2 threads, the new container or
        // TooLarge (never Corrupt), within the contract (the base's stream expands to `old`).
        for m in [16 << 10, 128 << 10, 4 << 20] {
            let tight = ndelta::DecodeOptions::default().max_memory(Some(m)).xz_memory(Some(1 << 20));
            let sizes = (base.len(), old.len(), delta.len(), target.len());
            let r1 = oracle::within("container", (m, 1), sizes, || ndelta::decode_with(&base, &delta, tight.threads(1)));
            let r2 = oracle::within("container", (m, 2), sizes, || ndelta::decode_with(&base, &delta, tight.threads(2)));
            assert_eq!(r1, r2, "level {level}, max_memory {m}: 1 and 2 threads differ");
            match r2 {
                Ok(out) => assert_eq!(out, target, "level {level}, max_memory {m}"),
                Err(ndelta::Error::TooLarge) => {}
                Err(e) => panic!("level {level}, max_memory {m}: {e:?}"),
            }
        }
    }
});
