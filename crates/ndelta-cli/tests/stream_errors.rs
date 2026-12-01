//! `encode --stream` names an error by where it came from: NEW too long for a 32-bit system's
//! memory is said so, not reported as a failure to read NEW (council round 2: Neon L2; the
//! other such error, a thread the system refused, is no error any more: `threads_refused.rs`).

#![cfg(all(unix, target_pointer_width = "32"))]
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn a_new_file_past_the_address_space_is_named() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli").join("stream-too-large");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (base, new) = (dir.join("base"), dir.join("new"));
    fs::write(&base, b"base").unwrap();
    // 5 GiB without data (a sparse file).
    fs::File::create(&new).unwrap().set_len(5 << 30).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_ndelta")).args(["encode", "-q", "--stream"]).arg(&base).arg(&new).arg("-o").arg(dir.join("d")).output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{stderr}");
    assert_eq!(stderr, format!("ndelta: NEW '{}' is too large for this system\n", new.display()));
    assert!(!dir.join("d").exists());
}
