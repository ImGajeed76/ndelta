#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta_deflate::correct::{corrections, rebuild};
use ndelta_deflate::inflate::inflate;

// Any bytes that inflate are a stream the corrections must rebuild bit for bit; corrections
// of a stream, damaged, must make rebuild fail or return, never panic.
fuzz_target!(|data: &[u8]| {
    let Some((&flip, data)) = data.split_first() else { return };
    let Ok(s) = inflate(data, 1 << 20) else {
        // Not a stream: as corrections for a text, they must not panic either.
        let _ = rebuild(data, data);
        return;
    };
    let raw = &data[..s.consumed];
    let c = corrections(raw, 1 << 20).expect("every stream has corrections");
    assert_eq!(rebuild(&s.plain, &c).as_deref(), Ok(raw));
    if !c.is_empty() {
        let mut bad = c.clone();
        let at = usize::from(flip) % bad.len();
        bad[at] ^= 1 << (flip % 8);
        let _ = rebuild(&s.plain, &bad);
        let _ = rebuild(&s.plain, &c[..at]);
    }
});
