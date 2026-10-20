//! Frames libzstd writes from arbitrary input (its level and checksum from the first byte)
//! decode to that input.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&head, rest)) = data.split_first() else {
        return;
    };
    let level = i32::from(head % 24) - 2;
    let mut c = zstd::bulk::Compressor::new(level).expect("compressor");
    c.include_checksum(head & 0x80 != 0).expect("checksum");
    let frame = c.compress(rest).expect("compress");
    assert_eq!(ndelta_zstd::decode(&frame, rest.len()).expect("our decode"), rest);
});
