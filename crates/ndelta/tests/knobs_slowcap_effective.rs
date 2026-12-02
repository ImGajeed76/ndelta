//! Research builds (`--cfg ndelta_knobs`): a cap asked for with `Options::max_slowdown` is packed
//! as not asked only where it is what the level does without it, its effective default: the
//! level's own cap, or `NDT_SLOWCAP`'s where that is set. So `NDT_SLOWCAP=0` (no cap) no longer
//! drops an asked cap, and asking for the knob's own value is not kept as a request (council
//! round 3: Sol L2). Each knob value in a child process (the knobs are read once).

#![cfg(ndelta_knobs)]
#![allow(clippy::unwrap_used)]

use ndelta::Options;

const CHILD: &str = "NDELTA_TEST_SLOWCAP_CHILD";

#[test]
fn an_asked_cap_against_the_effective_default() {
    let Some(knob) = std::env::var_os(CHILD) else {
        for knob in ["0", "200", "none"] {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", "an_asked_cap_against_the_effective_default", "--test-threads=1"]).env(CHILD, knob);
            if knob == "none" {
                c.env_remove("NDT_SLOWCAP");
            } else {
                c.env("NDT_SLOWCAP", knob);
            }
            let out = c.output().unwrap();
            assert!(out.status.success(), "NDT_SLOWCAP={knob}: {}", String::from_utf8_lossy(&out.stdout));
        }
        return;
    };
    let levels = [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)];
    for (level, own) in levels {
        let asked = |cap| Options::level(level).max_slowdown(cap);
        match knob.to_str().unwrap() {
            // No cap by the knob: the level's own cap, asked, is a request kept; none asked is
            // the knob's.
            "0" => {
                assert_ne!(Options::level(level), asked(Some(own)), "level {level}");
                assert_eq!(Options::level(level), asked(None), "level {level}");
            }
            "200" => {
                assert_ne!(Options::level(level), asked(Some(own)), "level {level}");
                assert_eq!(Options::level(level), asked(Some(200)), "level {level}");
            }
            _ => {
                assert_eq!(Options::level(level), asked(Some(own)), "level {level}");
                assert_ne!(Options::level(level), asked(Some(200)), "level {level}");
            }
        }
    }
}
