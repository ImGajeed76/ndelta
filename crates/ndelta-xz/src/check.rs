//! The integrity checks of xz: CRC32 and CRC64 (reflected, as in xz), SHA-256 (from
//! `ndelta-sha256`).

use alloc::boxed::Box;

/// The CRC32 table (polynomial 0xEDB88320). The seven more of slicing by 8 are built per call
/// on long inputs (`SLICE_MIN`), not stored: 21 KB less in a binary, about 2 µs per call.
static CRC32: [u32; 256] = crc_tables_32()[0];
/// The CRC64 table (ECMA-182 polynomial, reflected: 0xC96C5795D7870F42).
static CRC64: [u64; 256] = crc_tables_64()[0];
/// Inputs from this long are checked eight bytes at a time.
const SLICE_MIN: usize = 1 << 16;

const fn crc_tables_32() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

const fn crc_tables_64() -> [[u64; 256]; 8] {
    let mut t = [[0u64; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { 0xC96C_5795_D787_0F42 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

/// The CRC32 table (also liblzma's hash for its match finders).
pub(crate) fn crc32_table() -> &'static [u32; 256] {
    &CRC32
}

/// The CRC32 of `data`, continuing from `crc` (0 to start).
#[must_use]
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    let mut rest = data;
    if data.len() >= SLICE_MIN {
        let t = Box::new(crc_tables_32());
        let (words, tail) = data.as_chunks::<8>();
        for w in words {
            let lo = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ c;
            c = t[7][(lo & 0xff) as usize]
                ^ t[6][(lo >> 8 & 0xff) as usize]
                ^ t[5][(lo >> 16 & 0xff) as usize]
                ^ t[4][(lo >> 24) as usize]
                ^ t[3][usize::from(w[4])]
                ^ t[2][usize::from(w[5])]
                ^ t[1][usize::from(w[6])]
                ^ t[0][usize::from(w[7])];
        }
        rest = tail;
    }
    for &b in rest {
        c = CRC32[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// The CRC64 of `data`, continuing from `crc` (0 to start).
#[must_use]
pub fn crc64(crc: u64, data: &[u8]) -> u64 {
    let mut c = !crc;
    let mut rest = data;
    if data.len() >= SLICE_MIN {
        let t = Box::new(crc_tables_64());
        let (words, tail) = data.as_chunks::<8>();
        for w in words {
            let x = u64::from_le_bytes(*w) ^ c;
            c = t[7][(x & 0xff) as usize]
                ^ t[6][(x >> 8 & 0xff) as usize]
                ^ t[5][(x >> 16 & 0xff) as usize]
                ^ t[4][(x >> 24 & 0xff) as usize]
                ^ t[3][(x >> 32 & 0xff) as usize]
                ^ t[2][(x >> 40 & 0xff) as usize]
                ^ t[1][(x >> 48 & 0xff) as usize]
                ^ t[0][(x >> 56) as usize];
        }
        rest = tail;
    }
    for &b in rest {
        c = CRC64[((c ^ u64::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

pub use ndelta_sha256::sha256;

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;
    #[test]
    fn known_values() {
        assert_eq!(super::crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(super::crc64(0, b"123456789"), 0x995D_C9BB_DF19_39FA);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        assert_eq!(super::crc32(super::crc32(0, &data[..333]), &data[333..]), super::crc32(0, &data));
        assert_eq!(super::crc64(super::crc64(0, &data[..333]), &data[333..]), super::crc64(0, &data));
        // Long inputs take the sliced path, short pieces the bytewise one: the same CRCs.
        let long: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let (crc32, crc64) = long.chunks(30_000).fold((0, 0), |(a, b), p| (super::crc32(a, p), super::crc64(b, p)));
        assert_eq!(super::crc32(0, &long), crc32);
        assert_eq!(super::crc64(0, &long), crc64);
        let hex = |d: [u8; 32]| {
            use core::fmt::Write;
            d.iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            })
        };
        assert_eq!(hex(super::sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(super::sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex(super::sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
