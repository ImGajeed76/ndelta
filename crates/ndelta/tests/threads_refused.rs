//! Where the system refuses to start a thread (a process or thread limit: `RLIMIT_NPROC`, a
//! container's pids limit), the work runs on the threads already running or the calling one, with
//! the same output: no panic (council round 2: Opus N1, Sol 5, Neon M2). Encoding and decoding in
//! memory (segments, level 0's parts), streamed (`encode_stream`, `decode_stream`, and a filter
//! undone in place, `decode_stream_mut`), each asked for 8 threads in a child process whose
//! threads are refused.

#![cfg(all(feature = "std", target_os = "linux", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"), any(target_pointer_width = "64", target_env = "musl")))]
#![allow(clippy::unwrap_used, clippy::print_stdout, unsafe_code)]

use ndelta::{DecodeOptions, Limits, Options};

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

/// What each entry point gives on `threads` threads.
fn outputs(base: &[u8], new: &[u8], text: &[u8], text_new: &[u8], threads: usize) -> Vec<Vec<u8>> {
    let decode = DecodeOptions::default().threads(threads);
    let mut out = Vec::new();
    // In memory: segments at level 1, level 0's segments.
    for (b, n, level) in [(base, new, 1), (text, text_new, 1), (base, new, 0)] {
        let delta = ndelta::encode_with(b, n, Options::level(level).threads(threads));
        out.push(ndelta::decode_with(b, &delta, decode).unwrap());
        out.push(delta);
    }
    // Streamed, in 64 KiB segments.
    let limits = Limits::new().stream_segment_log(16);
    let mut delta = Vec::new();
    ndelta::encode_stream(base, new, new.len() as u64, &mut delta, Options::level(3).threads(threads).limits(limits)).unwrap();
    let mut decoded = Vec::new();
    ndelta::decode_stream(base, &delta[..], &mut decoded, decode).unwrap();
    out.push(decoded);
    // An in-place filter (1) around the segmented delta: undone in order as segments decode.
    let filtered = [&[0x20, 1][..], &delta].concat();
    let (mut base_mut, mut undone) = (base.to_vec(), Vec::new());
    ndelta::decode_stream_mut(&mut base_mut, &filtered[..], &mut undone, decode).unwrap();
    assert!(base_mut == base, "the base is as it was");
    out.push(undone);
    out.push(delta);
    out
}

#[test]
fn work_runs_where_threads_are_refused() {
    if std::env::var_os(CHILD).is_none() {
        return in_a_child("work_runs_where_threads_are_refused");
    }
    let (base, mut new) = (noise(8 << 20, 1), noise(8 << 20, 2));
    new[..4 << 20].copy_from_slice(&base[1 << 20..5 << 20]);
    let text: Vec<u8> = (0..).flat_map(|k: u32| format!("row {k:07}: {}\n", k.wrapping_mul(7919) % 1013).into_bytes()).take(6 << 20).collect();
    let mut text_new = text.clone();
    text_new.splice(1000..1000, b"inserted".iter().copied());
    let one = outputs(&base, &new, &text, &text_new, 1);
    assert!(one[0] == new && one[2] == text_new && one[4] == new && one[6] == new[..]);
    if refuse_threads() {
        println!("threads refused");
    }
    let many = outputs(&base, &new, &text, &text_new, 8);
    for (k, (a, b)) in one.iter().zip(&many).enumerate() {
        assert!(a == b, "output {k} differs");
    }
}
