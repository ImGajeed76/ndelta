#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

/// A base holding a gzip member, so that container deltas expand it.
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
/// ARM64 filter (`0x44` deltas).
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

// Arbitrary bytes as a delta against fixed bases: decoding must return, never panic. Panics
// that the container layer catches inside preflate are not ours: they turn into errors, so
// the hook stays quiet and only panics that escape fail the run.
fuzz_target!(|data: &[u8]| {
    static QUIET: OnceLock<()> = OnceLock::new();
    QUIET.get_or_init(|| std::panic::set_hook(Box::new(|_| {})));
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    let _ = ndelta::decode_with_limit(&base, data, 1 << 24);
    let _ = ndelta::decode_with_limit(&[], data, 1 << 24);
    let _ = ndelta::decode_with_limit(gzip_base(), data, 1 << 24);
    let _ = ndelta::decode_with_limit(arm64_base(), data, 1 << 24);
    let _ = ndelta::decode_with_limit(arm64_exec_base(), data, 1 << 24);
});
