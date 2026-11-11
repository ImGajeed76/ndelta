//! `ndelta info` and the encoder's layer switches.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// An empty directory for `name` under cargo's test scratch space.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn ndelta(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ndelta")).args(args).output().unwrap()
}

fn text(seed: u32, lines: u32) -> Vec<u8> {
    (0..lines).flat_map(|i| format!("the {i}th line of version {seed}, with the usual words in it\n").into_bytes()).collect()
}

#[test]
fn info_names_layers_and_what_a_decoder_needs() {
    let dir = scratch("info");
    let (base, new, delta) = (dir.join("base"), dir.join("new"), dir.join("delta"));
    fs::write(&base, text(1, 3000)).unwrap();
    let mut changed = text(1, 3000);
    changed.splice(5000..5000, text(2, 40));
    fs::write(&new, &changed).unwrap();
    for (level, extra) in [("-3", None), ("-5", Some("--no-words"))] {
        let mut args = vec!["encode", "-q", level];
        args.extend(extra);
        args.extend([base.to_str().unwrap(), new.to_str().unwrap(), "-o", delta.to_str().unwrap()]);
        let done = ndelta(&args);
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        let info = ndelta(&["info", base.to_str().unwrap(), delta.to_str().unwrap()]);
        let out = String::from_utf8(info.stdout).unwrap();
        assert!(info.status.success(), "{out}");
        assert!(out.contains(&format!("rebuilds {} bytes", changed.len())), "{out}");
        assert!(out.contains("\nlayers: "), "{out}");
        assert!(out.contains("decoding needs: features ") && out.contains("the base alone"), "{out}");
        if extra.is_some() {
            assert!(!out.contains("words"), "{out}");
        }
    }
    let usage = String::from_utf8(ndelta(&["--help"]).stdout).unwrap();
    assert!(usage.contains("-4|") && usage.contains("--no-words"), "{usage}");
}
