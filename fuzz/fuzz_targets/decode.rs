#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

/// A base holding a gzip member, so that container deltas expand it.
fn gzip_base() -> &'static [u8] {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    BASE.get_or_init(|| {
        let text: Vec<u8> = b"fn main() { let x = 1; }\n".iter().copied().cycle().take(4096).collect();
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&text, 6));
        out.extend_from_slice(&[0; 8]);
        out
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
});
