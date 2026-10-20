//! Decoding arbitrary bytes never panics, and accepts frames only where libzstd decodes them
//! to the same contents (frames libzstd turns down for their window's memory are skipped).
#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Read;

fuzz_target!(|data: &[u8]| {
    if let Ok(ours) = ndelta_zstd::decode(data, 1 << 22) {
        let mut decoder = zstd::stream::read::Decoder::new(data).expect("decoder");
        decoder.window_log_max(27).expect("window");
        let mut theirs = Vec::new();
        match decoder.read_to_end(&mut theirs) {
            Ok(_) => assert_eq!(ours, theirs),
            Err(e) if e.to_string().contains("too much memory") => {}
            Err(e) => panic!("libzstd refuses frames we accept: {e}"),
        }
    }
});
