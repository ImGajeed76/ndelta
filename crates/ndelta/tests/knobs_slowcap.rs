//! Research builds (`--cfg ndelta_knobs`) with `NDT_SLOWCAP` set: a cap asked for with
//! `Options::max_slowdown` is kept as asked, also where it equals the level's own, so that it
//! overrides the knob as it did before release builds packed it as not asked (council round 2:
//! Sol 8). Without the knob the packing is the release builds' (`contracts.rs`).

#![cfg(ndelta_knobs)]
#![allow(unsafe_code)]

use ndelta::Options;

#[test]
fn an_asked_cap_overrides_the_knob() {
    // SAFETY: the only test of this binary: no other thread reads the environment meanwhile.
    unsafe { std::env::set_var("NDT_SLOWCAP", "200") };
    for (level, cap) in [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
        assert_ne!(Options::level(level), Options::level(level).max_slowdown(Some(cap)), "level {level}");
    }
}
