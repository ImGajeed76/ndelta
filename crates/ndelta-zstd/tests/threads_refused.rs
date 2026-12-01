//! Where the system refuses to start a thread (`RLIMIT_NPROC`, a container's pids limit), the
//! jobs of a multithreaded frame run on the threads already running or the calling one: the same
//! frame, no panic (council round 2: Opus N1, Sol 5, Neon M2).

#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"), any(target_pointer_width = "64", target_env = "musl")))]
#![allow(clippy::unwrap_used, clippy::print_stdout, unsafe_code)]

use ndelta_zstd::{Libzstd, compress_stream_threads};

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
fn jobs_run_where_threads_are_refused() {
    if std::env::var_os(CHILD).is_none() {
        return in_a_child("jobs_run_where_threads_are_refused");
    }
    // 20 MiB at level 3: three jobs of 8 MiB.
    let src: Vec<u8> = (0..).flat_map(|k: u32| format!("line {k:08} {}\n", k.wrapping_mul(2_654_435_761) % 977).into_bytes()).take(20 << 20).collect();
    let one = compress_stream_threads(&src, 3, Libzstd::V1_5_7, (1, usize::MAX)).unwrap();
    if refuse_threads() {
        println!("threads refused");
    }
    let many = compress_stream_threads(&src, 3, Libzstd::V1_5_7, (8, usize::MAX)).unwrap();
    assert!(one == many, "the frame differs");
    assert_eq!(ndelta_zstd::decode(&many, src.len()).unwrap(), src);
}
