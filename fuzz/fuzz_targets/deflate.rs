#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta_deflate::inflate::inflate;
use ndelta_deflate::zlib::{Settings, deflate, find, reproduces};

// The first two bytes pick the settings: the stream inflates back, reproduces itself, and the
// settings found for it rebuild it.
fuzz_target!(|data: &[u8]| {
    let Some((&[a, b], plain)) = data.split_first_chunk::<2>() else { return };
    let Some(s) = Settings::from_bytes([a % 160, b]) else { return };
    let stream = deflate(plain, s);
    assert_eq!(inflate(&stream, plain.len()).map(|x| x.plain).as_deref(), Ok(plain));
    assert!(reproduces(plain, s, &stream));
    let found = find(plain, &stream).expect("its own settings at least");
    assert_eq!(deflate(plain, found), stream);
});
