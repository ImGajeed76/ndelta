//! Where the system starts some threads and refuses the next (a container's pids limit,
//! `RLIMIT_NPROC` at its edge), the blocks of a multithreaded stream are coded on the threads
//! that started and this one: the same stream (council round 3). Asked for 8 threads where
//! exactly N may start (N = 0, 1, 2, 3, 7): the test runs again in a child process in a user
//! namespace of its own, where the soft `RLIMIT_NPROC` counts only that process's threads (as
//! ndelta's `threads_partial.rs`). Where the system offers no such namespace, or does not refuse
//! (privileged), the test says so and passes, or fails where `NDELTA_TEST_THREADS_LIMITED` is set
//! (the gate).

#![cfg(all(
    feature = "std",
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"),
    any(target_pointer_width = "64", target_env = "musl")
))]
#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::print_stderr, unsafe_code)]

use ndelta_xz::{Params, encode_threads};

/// The thread limit in a user namespace of this process's own.
mod limit {
    use std::os::unix::process::CommandExt;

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

    const CHILD: &str = "NDELTA_TEST_THREADS_PARTIAL";
    /// Set: a test that cannot limit threads fails rather than skips.
    const REQUIRED: &str = "NDELTA_TEST_THREADS_LIMITED";
    /// Set: the tests act as where the system offers no user namespace (to test [`skipped`]).
    const NO_NAMESPACE: &str = "NDELTA_TEST_THREADS_NO_NAMESPACE";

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

    /// Makes `command` start in a user namespace of its own, the same user and group mapped.
    pub(crate) fn own_namespace(command: &mut std::process::Command) {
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
            put(c"/proc/self/gid_map", gids.as_bytes())
        };
        // SAFETY: the hook makes only system calls between fork and exec (its strings were made
        // before the fork).
        unsafe {
            command.pre_exec(hook);
        }
    }

    /// Runs `test` of this file again in a child process in a namespace of its own; returns
    /// whether this is that child. A system without such namespaces, or that does not refuse: the
    /// test is skipped ([`skipped`]).
    pub(crate) fn in_child(test: &str) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        if std::env::var_os(NO_NAMESPACE).is_some() {
            skipped("no user namespace of our own (as asked)");
            return false;
        }
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", test, "--nocapture", "--test-threads=1"]).env(CHILD, "1");
        own_namespace(&mut c);
        match c.output() {
            Ok(out) => {
                let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                assert!(out.status.success(), "child: {}\n{stdout}\n{stderr}", out.status);
                println!("{stdout}");
                if !stdout.contains("threads limited exactly") {
                    skipped(&format!("the system did not refuse threads (privileged?)\n{stdout}"));
                }
            }
            Err(e) => skipped(&format!("no user namespace of our own: {e}")),
        }
        false
    }

    /// A test that could not limit threads: said past the test harness's capture (seen in a quiet
    /// run), and a failure where `NDELTA_TEST_THREADS_LIMITED` is set (the gate: the guard runs
    /// wherever the gate runs, council round 4: Opus L1).
    fn skipped(why: &str) {
        assert!(std::env::var_os(REQUIRED).is_none(), "{REQUIRED} is set, and the test could not limit threads: {why}");
        let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("skipped: {why}\n").as_bytes());
    }

    /// This process's threads.
    pub(crate) fn threads() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status.lines().find_map(|l| l.strip_prefix("Threads:")).unwrap().trim().parse().unwrap()
    }

    /// Waits until this process has `count` threads (one that has ended is counted until the
    /// system has released it).
    fn settle(count: usize) {
        for _ in 0..20_000 {
            if threads() == count {
                return;
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
        panic!("threads did not end: {} running, {count} expected", threads());
    }

    /// The limit on threads, lifted as it was when dropped.
    pub(crate) struct Limit {
        base: usize,
        was: Rlimit,
    }

    impl Limit {
        /// From the threads running now (none of the library's).
        pub(crate) fn new() -> Self {
            let mut was = Rlimit { cur: 0, max: 0 };
            // SAFETY: `was` is a valid `struct rlimit` (two 64-bit counts on these targets).
            assert_eq!(unsafe { getrlimit(RLIMIT_NPROC, &raw mut was) }, 0);
            Self { base: threads(), was }
        }

        fn set(&self, cur: u64) {
            let limit = Rlimit { cur, max: self.was.max };
            // SAFETY: as in `new`; a soft limit up to the hard one needs no privilege.
            assert_eq!(unsafe { setrlimit(RLIMIT_NPROC, &raw const limit) }, 0);
        }

        /// Lets exactly `more` threads start besides those running, and checks it: whether the
        /// system refused the next (not where it lets this process pass the limit).
        pub(crate) fn allow(&self, more: usize) -> bool {
            settle(self.base);
            self.set((self.base + more) as u64);
            let gate = std::sync::RwLock::new(());
            let held = gate.write().unwrap();
            let started = std::thread::scope(|scope| {
                let mut started = 0;
                while started <= more && std::thread::Builder::new().spawn_scoped(scope, || drop(gate.read())).is_ok() {
                    started += 1;
                }
                drop(held);
                started
            });
            settle(self.base);
            if started > more {
                self.lift();
                return false;
            }
            assert_eq!(started, more, "threads that started under the limit");
            true
        }

        /// The limit as it was.
        pub(crate) fn lift(&self) {
            self.set(self.was.cur);
            settle(self.base);
        }
    }
}

#[test]
fn blocks_go_on_where_some_threads_are_refused() {
    if !limit::in_child("blocks_go_on_where_some_threads_are_refused") {
        return;
    }
    let limit = limit::Limit::new();
    // Eight blocks of 256 KiB.
    let plain: Vec<u8> = (0..).flat_map(|k: u32| format!("line {k:08} {}\n", k.wrapping_mul(2_654_435_761) % 977).into_bytes()).take(2 << 20).collect();
    let params = Params { level: 1, extreme: false, check: 1, block_size: 256 << 10 };
    let one = encode_threads(&plain, params, (1, usize::MAX), usize::MAX).unwrap();
    for more in [0, 1, 2, 3, 7] {
        if !limit.allow(more) {
            return;
        }
        let many = encode_threads(&plain, params, (8, usize::MAX), usize::MAX).unwrap();
        limit.lift();
        assert!(one == many, "{more} threads started: the stream differs");
        println!("{more} threads started, the same stream");
    }
    assert_eq!(ndelta_xz::decode(&one, plain.len()).map(|d| d.1), Some(plain));
    println!("threads limited exactly");
}
