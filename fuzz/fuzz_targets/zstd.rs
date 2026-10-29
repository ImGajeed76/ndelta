#![no_main]

use libfuzzer_sys::fuzz_target;

// Any input decodes or fails cleanly, also with matches reaching into a prefix.
fuzz_target!(|data: &[u8]| {
    let _ = ndelta_zstd::decode(data, 1 << 22);
    let prefix: Vec<u8> = b"fn main() { println!(\"hello\"); }\n".iter().copied().cycle().take(4096).collect();
    let _ = ndelta_zstd::decode_after(&prefix, data, 1 << 22);
});
