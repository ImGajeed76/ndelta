//! Where the system refuses to start a thread (`RLIMIT_NPROC`, a container's pids limit), the
//! command-line tool does its work on the threads already running or its own: `encode --stream`
//! (which reported the refusal as "cannot read NEW"), `decode` and `decode --list` (which aborted
//! as an internal error) give what they give on one thread (council round 2: Opus N1, Sol 5,
//! Neon M2, Neon L2).

#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"), any(target_pointer_width = "64", target_env = "musl")))]
#![allow(clippy::unwrap_used, unsafe_code)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn noise(len: usize, mut x: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

/// `ndelta args`, its threads refused where `refused` (the soft `RLIMIT_NPROC` set to 0 before it
/// starts: the system starts none of its threads, unless it runs privileged).
fn ndelta(args: &[&str], refused: bool) -> Output {
    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    unsafe extern "C" {
        fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    const RLIMIT_NPROC: i32 = 6;
    let mut c = Command::new(env!("CARGO_BIN_EXE_ndelta"));
    c.args(args);
    if refused {
        let refuse = || {
            let mut limit = Rlimit { cur: 0, max: 0 };
            // SAFETY: `limit` is a valid `struct rlimit` (two 64-bit counts on these targets).
            if unsafe { getrlimit(RLIMIT_NPROC, &raw mut limit) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.cur = 0;
            // SAFETY: as above; lowering the soft limit needs no privilege.
            if unsafe { setrlimit(RLIMIT_NPROC, &raw const limit) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: the hook makes only async-signal-safe calls between fork and exec, on a local
        // struct.
        unsafe {
            c.pre_exec(refuse);
        }
    }
    c.output().unwrap()
}

fn ok(o: &Output) {
    assert!(o.status.success(), "{}: {}", o.status, String::from_utf8_lossy(&o.stderr));
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn the_tool_works_where_threads_are_refused() {
    let dir = scratch("threads-refused");
    // Larger than the stream encoder's in-memory bound (16 MiB): coded in segments.
    let (base, mut new) = (noise(20 << 20, 1), noise(20 << 20, 2));
    new[..8 << 20].copy_from_slice(&base[2 << 20..10 << 20]);
    let (b, n) = (dir.join("base"), dir.join("new"));
    fs::write(&b, &base).unwrap();
    fs::write(&n, &new).unwrap();
    let (one, many) = (dir.join("one.nd"), dir.join("many.nd"));
    ok(&ndelta(&["encode", "-q", "-1", "--stream", "--threads", "1", p(&b), p(&n), "-o", p(&one)], false));
    ok(&ndelta(&["encode", "-q", "-1", "--stream", "--threads", "8", p(&b), p(&n), "-o", p(&many)], true));
    assert!(fs::read(&one).unwrap() == fs::read(&many).unwrap(), "the delta differs");
    let out = dir.join("out");
    ok(&ndelta(&["decode", "-q", "--threads", "8", p(&b), p(&many), "-o", p(&out)], true));
    assert!(fs::read(&out).unwrap() == new, "decoded");
    // A list of three items on up to four workers.
    let list = dir.join("list");
    let outs: Vec<PathBuf> = (0..3).map(|k| dir.join(format!("out{k}"))).collect();
    let lines: Vec<String> = outs.iter().map(|o| format!("{}\t{}\t{}", p(&b), p(o), p(&many))).collect();
    fs::write(&list, lines.join("\n")).unwrap();
    ok(&ndelta(&["decode", "-q", "--threads", "4", "--list", p(&list)], true));
    for o in &outs {
        assert!(fs::read(o).unwrap() == new, "{}", o.display());
    }
}
