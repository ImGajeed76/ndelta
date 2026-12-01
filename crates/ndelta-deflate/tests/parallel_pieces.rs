//! `deflate_parallel` panics where `map` breaks its contract (returns other than one piece per
//! start), as its `# Panics` section now says (council round 2: Neon #14, Opus N5).

use ndelta_deflate::zlib::{Settings, deflate, deflate_parallel};

fn text(len: usize) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("line {k}: {}\n", k.wrapping_mul(7919) % 101).into_bytes()).take(len).collect()
}

#[test]
fn a_map_of_all_the_pieces_makes_the_stream() {
    let plain = text(300_000);
    let whole = deflate(&plain, Settings::default());
    assert_eq!(deflate_parallel(&plain, Settings::default(), 1 << 16, |n, f| (0..n).map(f).collect()), whole);
}

#[test]
#[should_panic(expected = "one piece for each start")]
fn a_map_missing_a_piece_panics() {
    let plain = text(300_000);
    let _ = deflate_parallel(&plain, Settings::default(), 1 << 16, |n, f| (0..n - 1).map(f).collect());
}
