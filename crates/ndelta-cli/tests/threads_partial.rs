//! Where the system starts some threads and refuses the next (a container's pids limit,
//! `RLIMIT_NPROC` at its edge), the command-line tool goes on with the threads that started and
//! its own: `encode --stream`, `decode` (a segmented delta, and one an in-place filter is undone
//! around, which reported a good delta as corrupt with one thread started: council round 3) and
//! `decode --list` give what they give on one thread. Each runs in a user namespace of its own,
//! where the soft `RLIMIT_NPROC` counts only its threads, set to its one thread + N (N = 0, 1, 2,
//! 3, 7; ndelta's `threads_partial.rs` checks that exactly N then start). Where the system offers
//! no such namespace the test says so and passes, or fails where `NDELTA_TEST_THREADS_LIMITED` is
//! set (the gate).

#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"), any(target_pointer_width = "64", target_env = "musl")))]
#![allow(clippy::unwrap_used, clippy::print_stderr, unsafe_code)]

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

#[repr(C)]
#[derive(Clone, Copy)]
struct Rlimit {
    cur: u64,
    max: u64,
}
unsafe extern "C" {
    fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
    fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    fn unshare(flags: i32) -> i32;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn open(path: *const core::ffi::c_char, flags: i32, ...) -> i32;
    fn write(fd: i32, buf: *const core::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}
const RLIMIT_NPROC: i32 = 6;
const CLONE_NEWUSER: i32 = 0x1000_0000;
const O_WRONLY: i32 = 1;

/// Writes `bytes` to the file at `path`, with system calls only (between fork and exec).
fn put(path: &core::ffi::CStr, bytes: &[u8]) -> std::io::Result<()> {
    // SAFETY: `path` ends in a zero.
    let fd = unsafe { open(path.as_ptr(), O_WRONLY) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `bytes` is a live slice of that length.
    let wrote = unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) };
    // SAFETY: the descriptor opened above, closed once.
    unsafe { close(fd) };
    if usize::try_from(wrote).ok() != Some(bytes.len()) {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `ndelta args`, `more` threads besides its own allowed where given (in a user namespace of its
/// own, the same user and group mapped); `None` where the system offers no such namespace.
fn ndelta(args: &[&str], more: Option<u64>) -> Option<Output> {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ndelta"));
    c.args(args);
    if let Some(more) = more {
        let mut limit = Rlimit { cur: 0, max: 0 };
        // SAFETY: `limit` is a valid `struct rlimit` (two 64-bit counts on these targets).
        assert_eq!(unsafe { getrlimit(RLIMIT_NPROC, &raw mut limit) }, 0);
        limit.cur = 1 + more;
        // SAFETY: plain system calls.
        let (uid, gid) = (unsafe { getuid() }, unsafe { getgid() });
        let (uids, gids) = (format!("{uid} {uid} 1"), format!("{gid} {gid} 1"));
        let hook = move || {
            // SAFETY: a system call; the child has one thread (CLONE_NEWUSER needs that).
            if unsafe { unshare(CLONE_NEWUSER) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            put(c"/proc/self/uid_map", uids.as_bytes())?;
            put(c"/proc/self/setgroups", b"deny")?;
            put(c"/proc/self/gid_map", gids.as_bytes())?;
            // SAFETY: as above; a soft limit below the hard one needs no privilege.
            if unsafe { setrlimit(RLIMIT_NPROC, &raw const limit) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: the hook makes only system calls between fork and exec (its strings were made
        // before the fork).
        unsafe {
            c.pre_exec(hook);
        }
    }
    match c.output() {
        Ok(out) => Some(out),
        Err(e) if more.is_some() => {
            // Said past the test harness's capture, and a failure where `NDELTA_TEST_THREADS_LIMITED`
            // is set (the gate: the guard runs wherever the gate runs, council round 4: Opus L1).
            assert!(std::env::var_os("NDELTA_TEST_THREADS_LIMITED").is_none(), "NDELTA_TEST_THREADS_LIMITED is set, and no user namespace of our own: {e}");
            let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("skipped: no user namespace of our own: {e}\n").as_bytes());
            None
        }
        Err(e) => panic!("{e}"),
    }
}

fn ok(o: &Output, what: &str) {
    assert!(o.status.success(), "{what}: {}: {}", o.status, String::from_utf8_lossy(&o.stderr));
}

fn p(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn the_tool_goes_on_where_some_threads_are_refused() {
    let dir = scratch("threads-partial");
    // Larger than the stream encoder's in-memory bound (16 MiB): coded in segments.
    let (base, mut new) = (noise(20 << 20, 1), noise(20 << 20, 2));
    new[..8 << 20].copy_from_slice(&base[2 << 20..10 << 20]);
    let (b, n) = (dir.join("base"), dir.join("new"));
    fs::write(&b, &base).unwrap();
    fs::write(&n, &new).unwrap();
    let one = dir.join("one.nd");
    ok(&ndelta(&["encode", "-q", "-1", "--stream", "--threads", "1", p(&b), p(&n), "-o", p(&one)], None).unwrap(), "encode");
    // An in-place filter (x86 code) around the segmented delta, and what it decodes to on one
    // thread.
    let (filtered, undone) = (dir.join("filtered.nd"), dir.join("undone"));
    fs::write(&filtered, [&[0x20, 1][..], &fs::read(&one).unwrap()].concat()).unwrap();
    ok(&ndelta(&["decode", "-q", "--threads", "1", p(&b), p(&filtered), "-o", p(&undone)], None).unwrap(), "decode through the filter");
    let undone = fs::read(&undone).unwrap();
    let (many, out) = (dir.join("many.nd"), dir.join("out"));
    let list = dir.join("list");
    let outs: Vec<PathBuf> = (0..3).map(|k| dir.join(format!("out{k}"))).collect();
    let lines: Vec<String> = outs.iter().map(|o| format!("{}\t{}\t{}", p(&b), p(&one), p(o))).collect();
    fs::write(&list, lines.join("\n")).unwrap();
    for more in [0, 1, 2, 3, 7] {
        let Some(o) = ndelta(&["encode", "-q", "-f", "-1", "--stream", "--threads", "8", p(&b), p(&n), "-o", p(&many)], Some(more)) else { return };
        ok(&o, &format!("{more} threads: encode"));
        assert!(fs::read(&one).unwrap() == fs::read(&many).unwrap(), "{more} threads: the delta differs");
        ok(&ndelta(&["decode", "-q", "-f", "--threads", "8", p(&b), p(&many), "-o", p(&out)], Some(more)).unwrap(), &format!("{more} threads: decode"));
        assert!(fs::read(&out).unwrap() == new, "{more} threads: decoded");
        ok(&ndelta(&["decode", "-q", "-f", "--threads", "8", p(&b), p(&filtered), "-o", p(&out)], Some(more)).unwrap(), &format!("{more} threads: decode through the filter"));
        assert!(fs::read(&out).unwrap() == undone, "{more} threads: decoded through the filter");
        for o in &outs {
            let _ = fs::remove_file(o);
        }
        ok(&ndelta(&["decode", "-q", "--threads", "4", "--list", p(&list)], Some(more)).unwrap(), &format!("{more} threads: decode --list"));
        for o in &outs {
            assert!(fs::read(o).unwrap() == new, "{more} threads: {}", o.display());
        }
    }
}
