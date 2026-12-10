//! Research (`NDT_PHASES=1`, knobs builds on x86-64 Linux; hist round 45): user instructions and
//! calls per encode phase, counted by the processor (`perf_event_open`, this thread only: run
//! with one thread). Phases nest: each is counted under its path of enclosing phases, inclusive
//! of the ones inside it. A phase entered with a key (a hash of its inputs) also counts the calls
//! whose key it had seen before in this encode: work repeated on identical inputs. When the
//! outermost phase ends, every path is printed to standard error as
//! `NDTPHASE <path> <calls> <instructions> <repeated calls> <their instructions>`.
//! Without `ndelta_knobs`, or with `NDT_PHASES` unset, [`enter`] does nothing.

/// A phase, counted while it lives.
pub(crate) struct Guard {
    #[cfg(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64"))]
    on: bool,
}

/// Enters phase `name` with inputs `key` (0: none; see [`key`]).
#[inline(always)]
#[cfg_attr(not(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64")), allow(unused_variables))]
pub(crate) fn enter(name: &'static str, key: u64) -> Guard {
    #[cfg(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64"))]
    {
        Guard { on: imp::enter(name, key) }
    }
    #[cfg(not(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64")))]
    {
        Guard {}
    }
}

/// A key for [`enter`] from the bytes and numbers that make a phase's inputs (0 where phases
/// are not counted, without hashing anything).
#[inline(always)]
#[cfg_attr(not(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64")), allow(unused_variables))]
#[cfg_attr(not(feature = "containers"), allow(dead_code))]
pub(crate) fn key(bytes: &[&[u8]], numbers: &[u64]) -> u64 {
    #[cfg(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64"))]
    if imp::enabled() {
        // FNV-1a, 64 bits, over the lengths and bytes of every part, then the numbers.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |b: u8| h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        for part in bytes {
            for b in (part.len() as u64).to_le_bytes() {
                eat(b);
            }
            for &b in *part {
                eat(b);
            }
        }
        for n in numbers {
            for b in n.to_le_bytes() {
                eat(b);
            }
        }
        return h | 1;
    }
    0
}

/// `f` as phase `name` with inputs `key` ([`enter`]).
#[inline(always)]
pub(crate) fn during<T>(name: &'static str, key: u64, f: impl FnOnce() -> T) -> T {
    let _phase = enter(name, key);
    f()
}

impl Drop for Guard {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64"))]
        if self.on {
            imp::leave();
        }
    }
}

#[cfg(all(ndelta_knobs, target_os = "linux", target_arch = "x86_64"))]
mod imp {
    use crate::prelude::*;
    use alloc::collections::{BTreeMap, BTreeSet};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Totals {
        calls: u64,
        instructions: u64,
        repeats: u64,
        repeated: u64,
        keys: BTreeSet<u64>,
    }

    struct State {
        fd: i32,
        stack: Vec<(String, u64, u64)>,
        totals: BTreeMap<String, Totals>,
    }

    impl Drop for State {
        fn drop(&mut self) {
            if let Ok(fd) = usize::try_from(self.fd) {
                #[allow(unsafe_code)]
                // SAFETY: `fd` was returned by `open()` (`perf_event_open`) and is owned solely by
                // this thread-local `State`; Linux x86-64 `SYS_close` is 3.
                unsafe {
                    syscall5(3, fd, 0, 0, 0, 0);
                }
            }
        }
    }

    std::thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub(super) fn enabled() -> bool {
        crate::tune::get("PHASES", 0) == 1
    }

    /// `perf_event_open` for this thread's user-mode instructions (type hardware, config
    /// instructions, `exclude_kernel` and `exclude_hv`), counting from now.
    fn open() -> i32 {
        // perf_event_attr, the first version's 64 bytes: type, size, config, then the sample
        // fields, read_format and the flags word (bit 5 exclude_kernel, bit 6 exclude_hv).
        let mut attr = [0u64; 8];
        attr[0] = u64::from(64u32) << 32;
        attr[1] = 1;
        attr[5] = (1 << 5) | (1 << 6);
        #[allow(unsafe_code)]
        // SAFETY: the syscall reads 64 bytes of `attr`, which lives through the call; the other
        // arguments are integers (this thread, any CPU, no group, no flags).
        let fd = unsafe { syscall5(298, attr.as_ptr() as usize, 0, usize::MAX, usize::MAX, 0) };
        i32::try_from(fd).unwrap_or(-1)
    }

    fn read(fd: i32) -> u64 {
        let mut value = 0u64;
        #[allow(unsafe_code)]
        // SAFETY: the syscall writes at most 8 bytes into `value`, which lives through the call.
        let n = unsafe { syscall5(0, usize::try_from(fd).unwrap_or(usize::MAX), core::ptr::addr_of_mut!(value) as usize, 8, 0, 0) };
        if n == 8 { value } else { 0 }
    }

    /// A Linux system call with up to five arguments.
    #[allow(unsafe_code)]
    unsafe fn syscall5(n: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid call and arguments; `syscall` clobbers rcx and r11.
        unsafe {
            core::arch::asm!("syscall", inlateout("rax") n.cast_signed() => ret, in("rdi") a1, in("rsi") a2, in("rdx") a3,
                in("r10") a4, in("r8") a5, lateout("rcx") _, lateout("r11") _, options(nostack));
        }
        ret
    }

    pub(super) fn enter(name: &'static str, key: u64) -> bool {
        if !enabled() {
            return false;
        }
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            let state = s.get_or_insert_with(|| State { fd: open(), stack: Vec::new(), totals: BTreeMap::new() });
            if state.fd < 0 {
                return false;
            }
            let path = state.stack.last().map_or_else(|| String::from(name), |p| alloc::format!("{}/{name}", p.0));
            let now = read(state.fd);
            #[allow(clippy::disallowed_methods)] // research builds only: phases nest a few deep
            state.stack.push((path, now, key));
            true
        })
    }

    pub(super) fn leave() {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            let Some(state) = s.as_mut() else { return };
            let now = read(state.fd);
            let Some((path, start, key)) = state.stack.pop() else { return };
            let spent = now.saturating_sub(start);
            #[allow(clippy::disallowed_methods)] // knobs builds only: one total a path of phases (a few, a few deep)
            let t = state.totals.entry(path).or_default();
            t.calls += 1;
            t.instructions += spent;
            #[allow(clippy::disallowed_methods)] // knobs builds only: one key a call of a phase
            if key != 0 && !t.keys.insert(key) {
                t.repeats += 1;
                t.repeated += spent;
            }
            if state.stack.is_empty() {
                for (path, t) in core::mem::take(&mut state.totals) {
                    std::eprintln!("NDTPHASE {path} {} {} {} {}", t.calls, t.instructions, t.repeats, t.repeated);
                }
            }
        });
    }
}
