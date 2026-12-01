//! Positions summed to the top of a 32-bit address space (the gate runs these on i686): the
//! base of corrections and the base stream followed check a token's position against the text
//! before they narrow it or hash the bytes around it, in both lookups (council round 2, Sol 4).
//! On 64-bit targets the same tokens are refused as well: they make more than the text.

use ndelta_deflate::inflate::{COPY, STORED};
use ndelta_deflate::zlib::Following;

/// Packed stored blocks whose lengths add up to `2^32 - 1 - less` (65,535 x 65,537 is 2^32 - 1).
fn stored_to(less: u32) -> Vec<u32> {
    let mut tokens = vec![STORED | 65_535; 65_536];
    tokens.push(STORED | (65_535 - less));
    tokens
}

/// A literal at 2^32 - 1 (`usize::MAX` on 32-bit targets): hashed by the corrections' base.
#[cfg(feature = "correct")]
#[test]
fn corrections_base_refuses_a_token_past_the_text() {
    let mut tokens = stored_to(0);
    tokens.push(u32::from(b'a'));
    assert!(ndelta_deflate::correct::Base::from_packed(&[], tokens).is_none());
}

/// A copy of 3 bytes up to 2^32 - 1, then a literal there: the following's table hashes a token
/// after a copy.
#[test]
fn following_refuses_a_token_past_the_text() {
    let mut tokens = stored_to(3);
    tokens.push(COPY | 3 << 16 | 1);
    tokens.push(u32::from(b'a'));
    assert!(Following::try_new(&[], tokens.clone()).is_err());
    assert!(Following::new(&[], tokens).is_none());
}
