//! User-space instructions retired by this thread (and the threads it starts, counted as they
//! end), from the kernel's performance counters (`perf_event_open`, x86-64 Linux): the cost
//! oracle's measure of work. `None` where the counters cannot be had.

#![allow(dead_code)]

use std::io::Read;
use std::os::fd::FromRawFd;

#[allow(unsafe_code)]
unsafe fn syscall(n: usize, a: [usize; 5]) -> isize {
    let ret: isize;
    // SAFETY: a Linux system call with its arguments in registers, as the ABI passes them.
    unsafe {
        std::arch::asm!("syscall", inlateout("rax") n as isize => ret, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    ret
}

/// An open counter of user-space instructions.
pub struct Counter(std::fs::File);

impl Counter {
    pub fn new() -> Option<Self> {
        // perf_event_attr: type 0 (hardware), size 128, config 1 (instructions); flags: disabled,
        // inherit, exclude_kernel, exclude_hv.
        let mut attr = [0u64; 16];
        attr[0] = 128 << 32;
        attr[1] = 1;
        attr[5] = 1 | 2 | 1 << 5 | 1 << 6;
        #[allow(unsafe_code)]
        // SAFETY: perf_event_open(&attr, this process, any CPU, no group, no flags).
        let fd = unsafe { syscall(298, [attr.as_ptr() as usize, 0, usize::MAX, usize::MAX, 0]) };
        if fd < 0 {
            return None;
        }
        #[allow(unsafe_code)]
        // SAFETY: a descriptor the kernel just gave, owned from here on.
        Some(Self(unsafe { std::fs::File::from_raw_fd(fd as i32) }))
    }

    fn ioctl(&self, request: usize) {
        use std::os::fd::AsRawFd;
        #[allow(unsafe_code)]
        // SAFETY: PERF_EVENT_IOC_RESET / ENABLE / DISABLE on the counter's descriptor.
        unsafe {
            syscall(16, [self.0.as_raw_fd() as usize, request, 0, 0, 0]);
        }
    }

    /// The instructions `f` retires.
    pub fn count<R>(&mut self, f: impl FnOnce() -> R) -> (R, u64) {
        self.ioctl(0x2403);
        self.ioctl(0x2400);
        let r = f();
        self.ioctl(0x2401);
        let mut n = [0u8; 8];
        self.0.read_exact(&mut n).expect("a count");
        (r, u64::from_le_bytes(n))
    }
}
