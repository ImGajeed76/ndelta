#![no_main]

use libfuzzer_sys::fuzz_target;

// Arbitrary bytes as a delta against a fixed base: decoding must return, never panic.
fuzz_target!(|data: &[u8]| {
    let pattern = b"fn main() { let x = 1; }\n";
    let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
    let _ = ndelta::decode_with_limit(&base, data, 1 << 24);
    let _ = ndelta::decode_with_limit(&[], data, 1 << 24);
});
