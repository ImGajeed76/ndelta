//! Where the system starts some threads and refuses the next (a container's pids limit,
//! `RLIMIT_NPROC` at its edge), the work goes on with the threads that started and this one: the
//! same output as on one thread, nothing lost, nothing run twice (council round 3: a decode that
//! started one worker and was refused the second reported a good delta as corrupt). Every place
//! the library starts threads, each asked for 8 threads where exactly N may start (N = 0, 1, 2,
//! 3, 7), and the decodes' read-ahead held to the threads that started.
//!
//! How exactly N: each test runs again in a child process in a user namespace of its own, where
//! the soft `RLIMIT_NPROC` counts only that process's threads; the limit is set to the threads
//! running + N (and the count checked by starting threads until one is refused), then lifted.
//! Where the system offers no such namespace, or does not refuse (privileged), the test says so
//! and passes, or fails where `NDELTA_TEST_THREADS_LIMITED` is set (the gate).

#![cfg(all(
    feature = "std",
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64"),
    any(target_pointer_width = "64", target_env = "musl")
))]
#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::print_stderr, unsafe_code)]

use ndelta::{DecodeOptions, Limits, Options};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// The threads that may start in the cases.
const ALLOWED: [usize; 5] = [0, 1, 2, 3, 7];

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

fn text(len: usize, seed: u32) -> Vec<u8> {
    (0..).flat_map(|k: u32| format!("row {k:07}: {}\n", k.wrapping_mul(7919).wrapping_add(seed) % 1013).into_bytes()).take(len).collect()
}

/// A deflated zip entry (local header and data).
#[cfg(feature = "containers")]
#[allow(clippy::cast_possible_truncation)]
fn zip_entry(name: &str, plain: &[u8]) -> Vec<u8> {
    let data = miniz_oxide::deflate::compress_to_vec(plain, 6);
    let mut out = b"PK\x03\x04".to_vec();
    out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&data);
    out
}

/// A stored zip archive (local headers, central directory, end record) of `entries`.
#[cfg(feature = "containers")]
fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let (mut out, mut dir) = (Vec::new(), Vec::new());
    for &(name, data) in entries {
        let off = u32::try_from(out.len()).unwrap();
        let len = u32::try_from(data.len()).unwrap().to_le_bytes();
        let name_len = u16::try_from(name.len()).unwrap().to_le_bytes();
        out.extend_from_slice(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\x11\x11\x11\x11");
        out.extend_from_slice(&[len, len].concat());
        out.extend_from_slice(&name_len);
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        dir.extend_from_slice(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\x11\x11\x11\x11");
        dir.extend_from_slice(&[len, len].concat());
        dir.extend_from_slice(&name_len);
        dir.extend_from_slice(&[0u8; 12]);
        dir.extend_from_slice(&off.to_le_bytes());
        dir.extend_from_slice(name.as_bytes());
    }
    let (at, len, count) = (out.len(), dir.len(), u16::try_from(entries.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&dir);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&[count, count].concat());
    out.extend_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
    out.extend_from_slice(&u32::try_from(at).unwrap().to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

/// An in-place filter (x86 code) around `delta`: undone in order as the segments decode.
fn filtered(delta: &[u8]) -> Vec<u8> {
    [&[0x20, 1][..], delta].concat()
}

/// Every way a stream delta of `base` is decoded: `decode_stream`, `decode_stream_mut`, plain and
/// in-place filtered, with and without a memory limit, and in memory.
fn stream_decodes(base: &[u8], delta: &[u8], threads: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for decode in [DecodeOptions::default().threads(threads), DecodeOptions::default().threads(threads).max_memory(Some(512 << 20))] {
        let mut plain = Vec::new();
        ndelta::decode_stream(base, delta, &mut plain, decode).unwrap();
        out.push(plain);
        for d in [delta.to_vec(), filtered(delta)] {
            let (mut base_mut, mut undone) = (base.to_vec(), Vec::new());
            ndelta::decode_stream_mut(&mut base_mut, &d[..], &mut undone, decode).unwrap();
            assert!(base_mut == base, "the base is as it was");
            out.push(undone);
            out.push(ndelta::decode_with(base, &d, decode).unwrap());
        }
    }
    out
}

/// A place that starts threads, by name: what it gives, asked for a count of threads.
type Case = (&'static str, Box<dyn Fn(usize) -> Vec<Vec<u8>>>);

/// What each place that starts threads gives.
fn cases() -> Vec<Case> {
    let (base, mut new) = (noise(4 << 20, 1), noise(4 << 20, 2));
    new[..2 << 20].copy_from_slice(&base[1 << 20..3 << 20]);
    let (text_base, mut text_new) = (text(3 << 20, 0), text(3 << 20, 0));
    text_new.splice(1000..1000, b"inserted".iter().copied());
    text_new[2 << 20..(2 << 20) + 4].copy_from_slice(b"EDIT");
    let segments = Limits::new().stream_segment_log(16);
    let mut list: Vec<Case> = Vec::new();
    // In memory, data large enough for segments (level 0 decodes in parallel from 8 MiB).
    let (big_base, mut big_new) = (noise(12 << 20, 3), noise(12 << 20, 4));
    big_new[..6 << 20].copy_from_slice(&big_base[1 << 20..7 << 20]);
    for (name, level) in [("in memory, level 1, binary", 1), ("in memory, level 0", 0), ("in memory, level 3, binary", 3)] {
        let (base, new) = (big_base.clone(), big_new.clone());
        list.push((
            name,
            Box::new(move |threads| {
                let delta = ndelta::encode_with(&base, &new, Options::level(level).threads(threads));
                vec![ndelta::decode_with(&base, &delta, DecodeOptions::default().threads(threads)).unwrap(), delta]
            }),
        ));
    }
    for (name, level, data) in [("stream, level 3, binary", 3, (base.clone(), new.clone())), ("stream, level 1, text", 1, (text_base.clone(), text_new.clone()))] {
        let (base, new) = data;
        list.push((
            name,
            Box::new(move |threads| {
                let mut delta = Vec::new();
                ndelta::encode_stream(&base[..], &new[..], new.len() as u64, &mut delta, Options::level(level).threads(threads).limits(segments)).unwrap();
                let mut out = stream_decodes(&base, &delta, threads);
                out.push(delta);
                out
            }),
        ));
    }
    #[cfg(feature = "containers")]
    {
        // Deflate: the entries' streams are inflated, and made again on the threads.
        let (a, b) = (text(1 << 20, 3), text(1 << 20, 4));
        let mut b2 = b.clone();
        b2[500_000..500_004].copy_from_slice(b"EDIT");
        let (old, new) = ([zip_entry("a.txt", &a), zip_entry("b.txt", &b)].concat(), [zip_entry("a.txt", &b2), zip_entry("b.txt", &a)].concat());
        list.push((
            "in memory, deflated zip",
            Box::new(move |threads| {
                let delta = ndelta::encode_with(&old, &new, Options::level(3).threads(threads));
                vec![ndelta::decode_with(&old, &delta, DecodeOptions::default().threads(threads)).unwrap(), delta]
            }),
        ));
        // A stored zip past `archive_stream_from`: its entries as groups of segments.
        let entries = |edit: bool| {
            let mut payload = text(1_200_000, 5);
            if edit {
                payload[600_000..600_004].copy_from_slice(b"EDIT");
            }
            stored_zip(&[("one.txt", &payload), ("two.bin", &noise(300_000, 9)), ("three.txt", &text(700_000, 6))])
        };
        let (old, new) = (entries(false), entries(true));
        let limits = segments.archive_stream_from(Some(1 << 20));
        list.push((
            "archive groups (segmented layout)",
            Box::new(move |threads| {
                let delta = ndelta::encode_with(&old, &new, Options::level(2).threads(threads).limits(limits));
                let mut out = stream_decodes(&old, &delta, threads);
                let mut streamed = Vec::new();
                ndelta::encode_stream(&old[..], &new[..], new.len() as u64, &mut streamed, Options::level(2).threads(threads).limits(limits)).unwrap();
                out.extend(stream_decodes(&old, &streamed, threads));
                out.push(streamed);
                out.push(delta);
                out
            }),
        ));
    }
    list
}

#[test]
fn work_goes_on_where_some_threads_are_refused() {
    if !limit::in_child("work_goes_on_where_some_threads_are_refused") {
        return;
    }
    let limit = limit::Limit::new();
    for (name, case) in cases() {
        let one = case(1);
        for more in ALLOWED {
            if !limit.allow(more) {
                return;
            }
            let many = case(8);
            limit.lift();
            assert_eq!(one.len(), many.len(), "{name}");
            for (k, (a, b)) in one.iter().zip(&many).enumerate() {
                assert!(a == b, "{name}, {more} threads started: output {k} differs");
            }
            println!("{name}: {more} threads started, the same output");
        }
    }
    println!("threads limited exactly");
}

/// A decode asked for its threads reads no segments ahead to plan them: their count does not
/// depend on the segments' work. Before, 16 threads asked for held 32 segments' bodies (the whole
/// of this delta) before the first worker started, also where the system then started none
/// (council round 4: Sol L1). The bodies here are as large as the segments (noise).
///
/// The bound is a count of segments, not scaled from a one-thread decode measured first: what that
/// decode held beyond what was held before it varied run to run (33 bytes to 665,049 on i686),
/// and a low one failed the test (C7).
#[test]
fn bodies_are_not_read_ahead_where_threads_are_asked() {
    if !limit::in_child("bodies_are_not_read_ahead_where_threads_are_asked") {
        return;
    }
    let limit = limit::Limit::new();
    let (base, new) = (noise(1 << 20, 11), noise(8 << 20, 12));
    let segment = 256 << 10;
    let mut delta = Vec::new();
    let limits = Limits::new().stream_segment_log(18);
    ndelta::encode_stream(&base[..], &new[..], new.len() as u64, &mut delta, Options::level(1).threads(1).limits(limits)).unwrap();
    assert!(delta.len() > new.len(), "the bodies are as large as the segments: {}", delta.len());
    let decode = |threads: usize| {
        let mut out = Vec::with_capacity(new.len());
        let held = peak(|| {
            ndelta::decode_stream(&base, &delta[..], &mut out, DecodeOptions::default().threads(threads)).unwrap();
        });
        assert!(out == new, "decoded");
        held
    };
    println!("16 threads, none refused: {} bytes held at most", decode(16));
    for more in [0, 1] {
        if !limit.allow(more) {
            return;
        }
        let held = decode(16);
        limit.lift();
        // A segment's body and its decoded bytes for each segment in flight (on one thread one,
        // with one worker two ahead (`decode_ahead`) and the one read next), and a segment's size
        // for the decoder's own state (its reader and tables: about 145 KB here).
        // Reading all 32 bodies ahead held 8.8 MB with none started.
        let bound = (2 * (2 * more + 1) + 1) * segment;
        println!("{more} threads started: {held} bytes held at most (bound {bound})");
        assert!(held <= bound, "{more} threads started: {held} bytes held, more than {bound}");
    }
    println!("threads limited exactly");
}

/// A test that cannot limit threads says so past the test harness's capture, and fails where the
/// gate asks for the limit (`NDELTA_TEST_THREADS_LIMITED`): before, it passed in silence, and the
/// guard did not run where the system offered no user namespace (council round 4: Opus L1).
#[test]
fn a_test_that_cannot_limit_threads_is_seen() {
    let run = |required: bool| {
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "work_goes_on_where_some_threads_are_refused", "--test-threads=1"]).env("NDELTA_TEST_THREADS_NO_NAMESPACE", "1");
        if required {
            c.env("NDELTA_TEST_THREADS_LIMITED", "1");
        } else {
            c.env_remove("NDELTA_TEST_THREADS_LIMITED");
        }
        let out = c.output().unwrap();
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    };
    let (passed, said) = run(false);
    assert!(passed && said.contains("1 passed") && said.contains("skipped: no user namespace of our own"), "{said}");
    let (passed, said) = run(true);
    assert!(!passed && said.contains("NDELTA_TEST_THREADS_LIMITED is set"), "{said}");
}

/// Bytes allocated and not freed yet, and the most since `PEAK` was last set.
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            let live = LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed) + new_size - layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most bytes `f` holds at once beyond what was held before it.
fn peak(f: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    f();
    PEAK.load(Ordering::Relaxed) - before
}

#[test]
fn decoding_ahead_is_held_to_the_threads_that_started() {
    if !limit::in_child("decoding_ahead_is_held_to_the_threads_that_started") {
        return;
    }
    let limit = limit::Limit::new();
    // Text that codes small: the segments' bodies (read ahead whole, at any thread count) are
    // little beside the 256 KiB a decoded segment holds.
    let (base, new) = (text(1 << 20, 7), text(8 << 20, 8));
    let segment = 256 << 10;
    let mut delta = Vec::new();
    let limits = Limits::new().stream_segment_log(18);
    ndelta::encode_stream(&base[..], &new[..], new.len() as u64, &mut delta, Options::level(1).threads(1).limits(limits)).unwrap();
    assert!(delta.len() < segment * 2, "the delta is small: {}", delta.len());
    let decode = |threads: usize, filter: bool| {
        let d = if filter { filtered(&delta) } else { delta.clone() };
        let (mut base_mut, mut out) = (base.clone(), Vec::with_capacity(new.len()));
        let held = peak(|| {
            ndelta::decode_stream_mut(&mut base_mut, &d[..], &mut out, DecodeOptions::default().threads(threads)).unwrap();
        });
        assert!(out == new, "decoded");
        held
    };
    for filter in [false, true] {
        let one = decode(1, filter);
        for more in [0, 1] {
            if !limit.allow(more) {
                return;
            }
            let held = decode(16, filter);
            limit.lift();
            // On one thread: a segment at a time; with one worker: two ahead (`decode_ahead`).
            let bound = one + delta.len() + (2 * more + 1) * segment;
            println!("filter {filter}, {more} threads started: {held} bytes held at most ({one} on one thread, bound {bound})");
            assert!(held <= bound, "filter {filter}, {more} threads started: {held} bytes held, more than {bound}");
        }
    }
    println!("threads limited exactly");
}
