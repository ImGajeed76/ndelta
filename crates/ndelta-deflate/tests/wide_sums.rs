//! Lengths summed past the address space of a 32-bit target (the gate runs these on i686):
//! following a base stream and the corrections' base check their sums as on 64-bit, and the
//! public scan range takes any `from`.

use ndelta_deflate::inflate::STORED;
use ndelta_deflate::zlib::Following;

/// Packed stored blocks whose lengths add up to exactly 2^32: 65,537 of 65,535 bytes and one
/// of 1 (on 32-bit targets the sum wraps to 0).
fn stored_to_4_gib() -> Vec<u32> {
    let mut tokens = vec![STORED | 65_535; 65_537];
    tokens.push(STORED | 1);
    tokens
}

#[test]
fn following_refuses_lengths_past_the_text() {
    assert!(Following::try_new(&[], stored_to_4_gib()).is_err());
    assert!(Following::new(&[], stored_to_4_gib()).is_none());
}

#[cfg(feature = "correct")]
#[test]
fn corrections_base_refuses_lengths_past_the_text() {
    assert!(ndelta_deflate::correct::Base::from_packed(&[], stored_to_4_gib()).is_none());
}

#[test]
fn followable_takes_any_range() {
    let plain: Vec<u8> = (0..1u32 << 16).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let base = Following::new(&plain, vec![STORED | 65_535, STORED | 1]).expect("tokens make the text");
    assert_eq!(base.followable(&plain, usize::MAX, usize::MAX), 0);
    assert_eq!(base.followable(&plain, usize::MAX - 3, plain.len()), 0);
    assert_eq!(base.followable(&plain, plain.len(), 0), 0);
}

#[test]
fn followable_of_a_32_mib_base() {
    // 128 times the base's length (the bytes a parse takes to rejoin it, by its average token)
    // is 2^32 here.
    let len = 32u32 << 20;
    let plain: Vec<u8> = (0..len).map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()[3]).collect();
    let mut tokens = vec![STORED | 65_535; (len / 65_535) as usize];
    tokens.push(STORED | (len % 65_535));
    let base = Following::new(&plain, tokens).expect("tokens make the text");
    // Stored blocks have no copies to find the base by: nothing to take, and no overflow.
    assert_eq!(base.followable(&plain, 0, plain.len()), 0);
}
