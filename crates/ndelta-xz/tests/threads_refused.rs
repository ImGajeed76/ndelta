//! Where the system refuses to start a thread (`RLIMIT_NPROC`, a container's pids limit), the
//! blocks of a multithreaded stream are coded on the threads already running or the calling one:
//! the same stream, no panic (council round 2: Opus N1, Sol 5, Neon M2).

#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"), any(target_pointer_width = "64", target_env = "musl")))]
#![allow(clippy::unwrap_used, clippy::print_stdout, unsafe_code)]

use ndelta_xz::{Params, encode_threads};

/// The soft limit on the user's processes and threads (`RLIMIT_NPROC`) set to 0 in this
/// process: the system then starts no thread here (unless it runs with the privilege to pass
/// it, as root does). Whether a thread is refused after it.
fn refuse_threads() -> bool {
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
    let mut limit = Rlimit { cur: 0, max: 0 };
    // SAFETY: `limit` is a valid `struct rlimit` (two 64-bit counts on these targets).
    assert_eq!(unsafe { getrlimit(RLIMIT_NPROC, &raw mut limit) }, 0);
    limit.cur = 0;
    // SAFETY: as above; lowering the soft limit needs no privilege.
    assert_eq!(unsafe { setrlimit(RLIMIT_NPROC, &raw const limit) }, 0);
    std::thread::Builder::new().spawn(|| ()).map(std::thread::JoinHandle::join).is_err()
}

/// Runs this test again in a child process (`CHILD` set), whose result it takes.
fn in_a_child(test: &str) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "child: {}\n{stdout}\n{stderr}", out.status);
    if !stdout.contains("threads refused") {
        eprintln!("skipped: threads were not refused (privileged?)\n{stdout}");
    }
}

const CHILD: &str = "NDELTA_TEST_THREADS_REFUSED";

#[test]
fn blocks_are_coded_where_threads_are_refused() {
    if std::env::var_os(CHILD).is_none() {
        return in_a_child("blocks_are_coded_where_threads_are_refused");
    }
    // Four blocks of 256 KiB.
    let plain: Vec<u8> = (0..).flat_map(|k: u32| format!("line {k:08} {}\n", k.wrapping_mul(2_654_435_761) % 977).into_bytes()).take(1 << 20).collect();
    let params = Params { level: 1, extreme: false, check: 1, block_size: 256 << 10 };
    let one = encode_threads(&plain, params, (1, usize::MAX), usize::MAX).unwrap();
    if refuse_threads() {
        println!("threads refused");
    }
    let many = encode_threads(&plain, params, (8, usize::MAX), usize::MAX).unwrap();
    assert!(one == many, "the stream differs");
    assert_eq!(ndelta_xz::decode(&many, plain.len()).map(|d| d.1), Some(plain));
}
