#![no_main]

use libfuzzer_sys::fuzz_target;
use ndelta_deflate::correct::{Base, corrections, corrections_reusing, rebuild, rebuild_reusing};
use ndelta_deflate::inflate::{inflate, inflate_packed, inflate_tokens};
use ndelta_deflate::zlib::{Settings, deflate};

// Any bytes that inflate are a stream the corrections must rebuild bit for bit, also those
// that guess from a base stream (the stream itself, and zlib's of its text with a byte
// changed); corrections of a stream, damaged, must make rebuild fail or return, never panic.
fuzz_target!(|data: &[u8]| {
    let Some((&flip, data)) = data.split_first() else { return };
    let Ok(s) = inflate(data, 1 << 20) else {
        // Not a stream: as corrections for a text, they must not panic either.
        let _ = rebuild(data, data);
        if let Ok(own) = inflate_tokens(&deflate(data, Settings::default()), 1 << 20)
            && let Some(base) = Base::new(&own)
        {
            let _ = rebuild_reusing(data, data, Some(&base));
        }
        return;
    };
    let raw = &data[..s.consumed];
    // Every stream has corrections, but one with a length code the corrections cannot name.
    let Some(c) = corrections(raw, 1 << 20) else {
        assert!(inflate_tokens(raw, 1 << 20).expect("inflates again").long_258, "every stream has corrections");
        return;
    };
    assert_eq!(rebuild(&s.plain, &c).as_deref(), Ok(raw));
    let damage = |c: &[u8], base: Option<&Base<'_>>| {
        if !c.is_empty() {
            let mut bad = c.to_vec();
            let at = usize::from(flip) % bad.len();
            bad[at] ^= 1 << (flip % 8);
            let _ = rebuild_reusing(&s.plain, &bad, base);
            let _ = rebuild_reusing(&s.plain, &c[..at], base);
        }
    };
    damage(&c, None);
    let tokens = inflate_tokens(raw, 1 << 20).expect("inflates again");
    let mut changed = s.plain.to_vec();
    if let Some(b) = changed.get_mut(usize::from(flip) * 7 % s.plain.len().max(1)) {
        *b ^= flip | 1;
    }
    let other = inflate_tokens(&deflate(&changed, Settings::default()), 1 << 20).expect("zlib's stream inflates");
    for b in [&tokens, &other] {
        let Some(base) = Base::new(b) else { continue };
        let c = corrections_reusing(&tokens, raw, Some(&base)).expect("every stream has corrections");
        assert_eq!(rebuild_reusing(&s.plain, &c, Some(&base)).as_deref(), Ok(raw));
        damage(&c, Some(&base));
        // As the decoder makes the base: from its packed tokens and plain text.
        let raw_base = if std::ptr::eq(b, &tokens) { raw.to_vec() } else { deflate(&changed, Settings::default()) };
        let packed = Base::from_packed(&b.plain, inflate_packed(&raw_base, 1 << 20).expect("inflates")).expect("same text");
        assert_eq!(rebuild_reusing(&s.plain, &c, Some(&packed)).as_deref(), Ok(raw));
    }
});
