#![no_main]

use libfuzzer_sys::fuzz_target;
use miniz_oxide::inflate::{TINFLStatus, decompress_slice_iter_to_slice};
use ndelta_deflate::inflate::{Token, inflate, inflate_tokens};

const LIMIT: usize = 1 << 20;

// Inflate agrees with miniz_oxide on what is a stream and on its plain text, and the tokens it
// records rebuild that text.
fuzz_target!(|data: &[u8]| {
    let ours = inflate(data, LIMIT);
    let mut out = vec![0u8; LIMIT];
    let theirs = decompress_slice_iter_to_slice(&mut out, std::iter::once(data), false, true);
    match (&ours, theirs) {
        (Ok(s), Ok(n)) => assert_eq!(&s.plain[..], &out[..n], "plain text"),
        (Ok(_), Err(e)) => panic!("only ours inflates: {e:?}"),
        (Err(ndelta_deflate::Error::Limit), Err(TINFLStatus::HasMoreOutput)) | (Err(_), Err(_)) => {}
        (Err(e), Ok(_)) => panic!("only miniz_oxide inflates: {e:?}"),
    }
    let Ok(s) = ours else { return };
    let t = inflate_tokens(data, LIMIT).expect("same result with tokens");
    assert_eq!((&t.plain[..], t.consumed), (&s.plain[..], s.consumed));
    let mut rebuilt = Vec::new();
    for b in &t.blocks {
        if b.tokens.is_empty() {
            rebuilt.extend_from_slice(&t.plain[b.plain.clone()]);
        }
        for tok in &t.tokens[b.tokens.clone()] {
            match *tok {
                Token::Literal(x) => rebuilt.push(x),
                Token::Copy { len, dist } => {
                    for _ in 0..len {
                        rebuilt.push(rebuilt[rebuilt.len() - usize::from(dist)]);
                    }
                }
            }
        }
        assert_eq!(rebuilt.len(), b.plain.end);
    }
    assert_eq!(&rebuilt[..], &t.plain[..]);
});
