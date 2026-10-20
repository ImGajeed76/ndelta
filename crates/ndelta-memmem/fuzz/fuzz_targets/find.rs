//! `find` and `find_byte` give memchr's answers; the first input byte splits needle from
//! haystack.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else {
        return;
    };
    let (needle, haystack) = rest.split_at(usize::from(split).min(rest.len()));
    assert_eq!(ndelta_memmem::find(haystack, needle), memchr::memmem::find(haystack, needle));
    if let Some(&byte) = needle.first() {
        assert_eq!(ndelta_memmem::find_byte(haystack, byte), memchr::memchr(byte, haystack));
    }
});
