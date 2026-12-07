//! What the tool needs from the system: base and delta files mapped (64-bit Unix, Windows) with
//! their read failures reported, the allocator set up for bulk (glibc), and inputs mapped or read.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Where base files are mapped: 64-bit Unix, where `mmap` takes the same arguments
/// everywhere (`off_t` is 64 bits; the protection and flag values below are common to Linux,
/// macOS and the BSDs). Elsewhere they are read.
#[cfg(all(unix, target_pointer_width = "64"))]
pub(crate) mod unix {
    use std::ffi::{c_int, c_void};

    pub(crate) const PROT_READ: c_int = 1;
    pub(crate) const PROT_WRITE: c_int = 2;
    pub(crate) const MAP_PRIVATE: c_int = 2;
    /// Linux charges a private writable mapping its whole length against the memory it will
    /// commit unless told not to: a 20 GB base was refused on an 11 GB machine (ENOMEM). Only
    /// pages a filter rewrites need memory. Elsewhere 0 (macOS ignores the flag).
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6")))]
    pub(crate) const MAP_NORESERVE: c_int = 0x0400;
    #[cfg(all(target_os = "linux", any(target_arch = "sparc", target_arch = "sparc64")))]
    pub(crate) const MAP_NORESERVE: c_int = 0x0040;
    #[cfg(all(target_os = "linux", not(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
    pub(crate) const MAP_NORESERVE: c_int = 0x4000;
    #[cfg(not(target_os = "linux"))]
    pub(crate) const MAP_NORESERVE: c_int = 0;
    /// `MAP_FAILED`.
    pub(crate) const FAILED: *mut c_void = usize::MAX as *mut c_void;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        pub(crate) fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
        pub(crate) fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn signal(signum: c_int, handler: usize) -> usize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn _exit(status: c_int) -> !;
    }

    #[cfg(all(target_os = "linux", not(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
    const SIGBUS: c_int = 7;
    #[cfg(any(not(target_os = "linux"), target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))]
    const SIGBUS: c_int = 10;

    /// A mapped input that shrinks while it is read (another program truncating or rewriting
    /// it) raises SIGBUS on the first page past its new end: the process would die with no
    /// message. This reports it and exits with status 1, as a failed read would. Only
    /// async-signal-safe calls (`write`, `_exit`).
    extern "C" fn on_sigbus(_: c_int) {
        const MESSAGE: &[u8] = b"ndelta: an input file changed size while it was read\n";
        super::temps::remove_all();
        // SAFETY: writes a static buffer to stderr (async-signal-safe).
        #[allow(unsafe_code)]
        unsafe {
            write(2, MESSAGE.as_ptr().cast(), MESSAGE.len());
        }
        // SAFETY: ends the process at once (async-signal-safe).
        #[allow(unsafe_code)]
        unsafe {
            _exit(1);
        }
    }

    /// Installs the SIGBUS handler, once.
    pub(crate) fn catch_sigbus() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: `on_sigbus` has the signature a signal handler needs.
            #[allow(unsafe_code)]
            unsafe {
                signal(SIGBUS, on_sigbus as extern "C" fn(c_int) as usize);
            }
        });
    }
}

/// glibc's allocator for inputs of `MALLOC_TUNE_MIN` bytes or more: blocks of up to
/// `MMAP_THRESHOLD` bytes from the heap rather than each from a mapping of its own, with the
/// heap grown `TOP_PAD` at a time (in steps the kernel backs with huge pages). A freed buffer
/// is then reused rather than its pages unmapped and faulted in again by the next one: a 1.5
/// MB PNG decode took 961 page faults and 3.8 ms, then 374 and 2.8 ms (each fault costs a few
/// microseconds on a VM). From 256 KiB on it pays (0.5 MB packages decoded 11% faster than with
/// a 1 MiB gate, documents the same); for tiny inputs the first huge page cost more than it
/// saved (documents 7-11% slower). Larger blocks are still mapped and given back when freed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) mod malloc {
    use std::ffi::{c_int, c_long, c_void};
    use std::mem::MaybeUninit;
    use std::sync::{Mutex, OnceLock};

    const M_TOP_PAD: c_int = -2;
    const M_MMAP_THRESHOLD: c_int = -3;
    const MMAP_THRESHOLD: c_int = 32 << 20;
    const TOP_PAD: c_int = 4 << 20;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn mallopt(param: c_int, value: c_int) -> c_int;
        fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
        fn sysconf(name: c_int) -> c_long;
    }

    /// `_SC_PAGESIZE` (glibc, every Linux architecture).
    const SC_PAGESIZE: c_int = 30;

    /// The system's page size: 4 KiB on x86-64, 4, 16 or 64 KiB on ARM64, 64 KiB on POWER. The
    /// kernel rounds an advice's length up to whole pages, so ranges are cut to these, not to 4
    /// KiB. `None` (nothing is advised) if the system gives no power of two.
    fn page() -> Option<usize> {
        static PAGE: OnceLock<Option<usize>> = OnceLock::new();
        *PAGE.get_or_init(|| {
            // SAFETY: sysconf only reads a system value.
            #[allow(unsafe_code)]
            let size = unsafe { sysconf(SC_PAGESIZE) };
            usize::try_from(size).ok().filter(|p| p.is_power_of_two())
        })
    }

    /// The whole pages of `page` bytes inside `start..start + len`, as (from, to); empty when
    /// `to <= from`.
    pub(super) const fn inside(start: usize, len: usize, page: usize) -> (usize, usize) {
        (start.next_multiple_of(page), (start + len) & !(page - 1))
    }

    /// The delta files now decoded where they are mapped, as (start, end): the only memory
    /// [`release`] gives back. A page of a private file mapping that was never written is
    /// dropped and read back from the file unchanged, whereas an anonymous page (a delta read
    /// into memory) would read back as zeros: its bytes would change behind the decoder's `&[u8]`.
    static MAPPED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    /// While it lives, `delta` (a private mapping of a delta file, never written) may be given
    /// back as it is decoded.
    pub(crate) struct MappedDelta(usize, usize);

    impl MappedDelta {
        pub(crate) fn new(delta: &[u8]) -> Self {
            let range = (delta.as_ptr() as usize, delta.as_ptr() as usize + delta.len());
            MAPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(range);
            Self(range.0, range.1)
        }
    }

    impl Drop for MappedDelta {
        fn drop(&mut self) {
            let mut mapped = MAPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(k) = mapped.iter().position(|&r| r == (self.0, self.1)) {
                mapped.swap_remove(k);
            }
        }
    }

    /// Output buffers from this size are populated.
    const POPULATE_MIN: usize = 64 << 10;
    const MADV_POPULATE_WRITE: c_int = 23;

    /// Decodes of inputs below `POPULATE_MAX` bytes in total have the room for their output
    /// given all its pages at once, in one `madvise`, instead of one page fault per page as it
    /// is written: level 2 decodes with a 64 KiB-1 MiB base 2.6-3.8% faster (2026-10-29). Only
    /// the output: populating every large block also took the model tables, mostly never
    /// touched (small fonts at level 3 decoded 20-27% slower). Not for large decodes: there the
    /// threads fault their parts of the output in parallel, and one thread populating it all
    /// was up to 7% slower (level 1, 15-41 MB). Kernels before 5.14 refuse the advice; the
    /// pages then fault in as before.
    ///
    /// Every decode's output rooms take transparent huge pages only in the 2 MiB blocks they
    /// fill ([`edges`]).
    pub(crate) fn output_pages(total: u64) {
        ndelta::set_output_pages(if total < POPULATE_MAX { populate } else { edges });
        ndelta::set_input_release(release);
    }

    const MADV_DONTNEED: c_int = 4;

    /// Gives back the whole pages of `part`, a stretch of a mapped delta ([`MappedDelta`]) the
    /// decoder has read for the last time: the literal blocks of a one-stream delta were held
    /// with the whole output to the end (compressed data: as much again as the output). Parts
    /// of other memory (a delta read into memory) are left. Stretches under 16 KiB are left too
    /// (a system call each; the decoder gives back one literal block, at most 128 KiB, at a
    /// time).
    #[allow(unsafe_code)]
    pub(super) fn release(part: &[u8]) {
        // Research (`NDT_RELEASE=0`): nothing given back.
        #[cfg(ndelta_knobs)]
        if std::env::var_os("NDT_RELEASE").is_some_and(|v| v == "0") {
            return;
        }
        let Some(page) = page() else { return };
        let (start, end) = (part.as_ptr() as usize, part.as_ptr() as usize + part.len());
        let (from, to) = inside(start, part.len(), page);
        if to.saturating_sub(from) < (16 << 10) {
            return;
        }
        let mapped = MAPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if mapped.iter().any(|&(lo, hi)| lo <= start && end <= hi) {
            // SAFETY: whole pages inside `part`, of a private mapping of a delta file that this
            // process never writes (`MappedDelta`): the pages are dropped and, if read again,
            // read back from the file unchanged. The decoder does not read them again
            // (`ndelta::set_input_release`).
            unsafe {
                madvise(from as *mut c_void, to - from, MADV_DONTNEED);
            }
        }
    }
    const POPULATE_MAX: u64 = 4 << 20;

    /// A transparent huge page's size (x86-64, ARM64 with 4 KiB pages).
    const HUGE: usize = 2 << 20;
    const MADV_NOHUGEPAGE: c_int = 15;

    /// Keeps transparent huge pages out of the 2 MiB blocks an output room only partly covers
    /// (at its start and end, or all of it when it fills none): a huge page there was resident
    /// whole for the part written, up to 2 MiB more per room (where the system gives huge pages
    /// to all memory). The blocks the room fills keep theirs (half the page faults: room for a
    /// huge page in large output buffers, 2026-10-19). The advice only splits the mapping where
    /// the room's blocks end; refused, the pages come as before.
    #[allow(unsafe_code)]
    fn edges(room: &mut [MaybeUninit<u8>]) {
        // Research (`NDT_THPEDGE=0`): huge pages wherever the system puts them.
        #[cfg(ndelta_knobs)]
        if std::env::var_os("NDT_THPEDGE").is_some_and(|v| v == "0") {
            return;
        }
        let Some(page) = page() else { return };
        let start = room.as_mut_ptr() as usize;
        let end = start + room.len();
        let (full_from, full_to) = (start.next_multiple_of(HUGE), end & !(HUGE - 1));
        let advise = |from: usize, to: usize| {
            let (from, to) = (from & !(page - 1), to.next_multiple_of(page));
            if to > from {
                // SAFETY: the advice covers whole pages this process has mapped (those `room`
                // is in); it only says how to back them, which leaves their contents.
                unsafe {
                    madvise(from as *mut c_void, to - from, MADV_NOHUGEPAGE);
                }
            }
        };
        if full_to <= full_from {
            advise(start, end);
        } else {
            advise(start, full_from);
            advise(full_to, end);
        }
    }

    #[allow(unsafe_code)]
    fn populate(room: &mut [MaybeUninit<u8>]) {
        edges(room);
        if room.len() < POPULATE_MIN {
            return;
        }
        let Some(page) = page() else { return };
        let (start, end) = inside(room.as_mut_ptr() as usize, room.len(), page);
        if end > start {
            // SAFETY: the advice covers whole pages inside `room`, memory this process owns;
            // it only backs them with memory (holding what was there), as writing would.
            unsafe {
                madvise(start as *mut c_void, end - start, MADV_POPULATE_WRITE);
            }
        }
    }

    /// For inputs of `total` bytes, before their bulk is allocated.
    pub(crate) fn tune(total: u64) {
        if total < super::MALLOC_TUNE_MIN {
            return;
        }
        for (param, value) in [(M_MMAP_THRESHOLD, MMAP_THRESHOLD), (M_TOP_PAD, TOP_PAD)] {
            // SAFETY: mallopt only sets the allocator's parameters (before anything is
            // allocated in bulk); a refused value leaves the default.
            #[allow(unsafe_code)]
            unsafe {
                mallopt(param, value);
            }
        }
    }
}

/// Inputs from which [`malloc::tune`] sets the allocator up for bulk.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) const MALLOC_TUNE_MIN: u64 = 256 << 10;

/// Lock-free table of mapped view ranges `(start, len)` read by the Windows vectored exception
/// handler without locking or allocating. Each slot carries a generation/state word (`seq`):
/// low 2 bits `0` = FREE, `1` = WRITING, `2` = LIVE, `3` = REMOVING, upper bits = monotonic
/// generation. Writers claim a slot, fence, then store `(start, len)`; readers snapshot `seq`,
/// read `(start, len)`, fence, and re-check `seq`, so a concurrent `remove` + `add` in the same
/// slot can never tear `(start, len)`.
#[cfg(any(test, all(windows, target_pointer_width = "64")))]
mod views {
    use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering, fence};

    const SLOTS: usize = 16;
    const STATE_MASK: usize = 3;
    const FREE: usize = 0;
    const LIVE: usize = 2;

    struct Slot {
        seq: AtomicUsize,
        start: AtomicUsize,
        len: AtomicUsize,
    }

    impl Slot {
        const fn new() -> Self {
            Self { seq: AtomicUsize::new(0), start: AtomicUsize::new(0), len: AtomicUsize::new(0) }
        }
    }

    struct Chunk {
        slots: [Slot; SLOTS],
        next: AtomicPtr<Chunk>,
    }

    impl Chunk {
        const fn new() -> Self {
            Self { slots: [const { Slot::new() }; SLOTS], next: AtomicPtr::new(std::ptr::null_mut()) }
        }
    }

    pub(super) struct ViewTable {
        first: Chunk,
    }

    impl ViewTable {
        pub(super) const fn new() -> Self {
            Self { first: Chunk::new() }
        }

        fn chunks(&self) -> impl Iterator<Item = &Chunk> {
            let mut at: *const Chunk = &raw const self.first;
            std::iter::from_fn(move || {
                // SAFETY: `at` is null, `&self.first`, or a leaked chunk that lives forever.
                #[allow(unsafe_code)]
                let chunk = unsafe { at.as_ref() }?;
                at = chunk.next.load(Ordering::Acquire);
                Some(chunk)
            })
        }

        /// Records a mapped view (`start != 0`, `len != 0`), adding a chunk if every slot is taken.
        pub(super) fn add(&self, start: usize, len: usize) {
            loop {
                for slot in self.chunks().flat_map(|c| c.slots.iter()) {
                    let s = slot.seq.load(Ordering::Acquire);
                    if s & STATE_MASK == FREE
                        && slot.seq.compare_exchange(s, s.wrapping_add(1), Ordering::AcqRel, Ordering::Relaxed).is_ok()
                    {
                        // Orders the claim before the stores below for readers whose loads see
                        // them (their acquire fence): else a reader could pair a new `start` or
                        // `len` with the old `seq` and take a torn view (weak memory orders; Miri).
                        fence(Ordering::Release);
                        slot.start.store(start, Ordering::Relaxed);
                        slot.len.store(len, Ordering::Relaxed);
                        slot.seq.store(s.wrapping_add(2), Ordering::Release);
                        return;
                    }
                }
                let fresh: &'static mut Chunk = Box::leak(Box::new(Chunk::new()));
                let mut tail = self.chunks().last().unwrap_or(&self.first);
                while let Err(next) = tail.next.compare_exchange(std::ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
                    // SAFETY: another thread linked a chunk in; it lives forever.
                    #[allow(unsafe_code)]
                    let next = unsafe { &*next };
                    tail = next;
                }
            }
        }

        /// Forgets a view recorded by [`Self::add`].
        pub(super) fn remove(&self, start: usize) {
            for slot in self.chunks().flat_map(|c| c.slots.iter()) {
                let s = slot.seq.load(Ordering::Acquire);
                if s & STATE_MASK == LIVE
                    && slot.start.load(Ordering::Relaxed) == start
                    && slot.seq.compare_exchange(s, s.wrapping_add(1), Ordering::AcqRel, Ordering::Relaxed).is_ok()
                {
                    // As in `add`.
                    fence(Ordering::Release);
                    slot.start.store(0, Ordering::Relaxed);
                    slot.len.store(0, Ordering::Relaxed);
                    slot.seq.store(s.wrapping_add(2), Ordering::Release);
                    return;
                }
            }
        }

        /// Whether `address` lies inside any currently live view (lock-free, no allocation).
        pub(super) fn contains(&self, address: usize) -> bool {
            self.chunks().flat_map(|c| c.slots.iter()).any(|slot| loop {
                let s1 = slot.seq.load(Ordering::Acquire);
                if s1 & STATE_MASK != LIVE {
                    return false;
                }
                let start = slot.start.load(Ordering::Relaxed);
                let len = slot.len.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                let s2 = slot.seq.load(Ordering::Relaxed);
                if s1 == s2 {
                    return address.wrapping_sub(start) < len;
                }
            })
        }
    }

    #[cfg(test)]
    #[test]
    fn views_track_add_remove_and_concurrent_reuse_without_tearing() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        // Static so leaked overflow chunks (if any) outlive the test cleanly.
        static TABLE: ViewTable = ViewTable::new();
        for k in 0..SLOTS + 4 {
            let start = 0x10_0000 + k * 0x1000;
            TABLE.add(start, 0x400);
            assert!(TABLE.contains(start));
            assert!(TABLE.contains(start + 0x3ff));
            assert!(!TABLE.contains(start + 0x400));
        }
        for k in 0..SLOTS + 4 {
            let start = 0x10_0000 + k * 0x1000;
            TABLE.remove(start);
            assert!(!TABLE.contains(start));
        }
        // Concurrent slot reuse: one view is small at 0x20_0000..+0x100, the other is huge
        // at 0x80_0000..+0x10_0000. A torn read pairing (0x20_0000, 0x10_0000) would falsely
        // report 0x20_8000 as inside a view.
        let done = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let mut checks = 0u64;
            while !reader_done.load(Ordering::Relaxed) {
                assert!(!TABLE.contains(0x20_8000), "torn (start, len) observed after {checks} checks");
                checks += 1;
            }
        });
        // Miri (which also tries the weak memory orders' reorderings) runs 200. Without the
        // writers' release fences in `add` and `remove` this failed under Miri (seed 12 of
        // `-Zmiri-many-seeds=0..16`: a reader paired a new `len` with the old `seq`); x86's
        // stronger order never shows it, so natively it passes either way (a Miri-only check).
        for _ in 0..if cfg!(miri) { 200 } else { 10_000 } {
            TABLE.add(0x20_0000, 0x100);
            TABLE.remove(0x20_0000);
            TABLE.add(0x80_0000, 0x10_0000);
            TABLE.remove(0x80_0000);
        }
        done.store(true, Ordering::Relaxed);
        reader.join().expect("reader thread");
    }
}

/// Windows' file mapping calls (kernel32), for 64-bit [`Mapped`].
#[cfg(all(windows, target_pointer_width = "64"))]
pub(crate) mod win {
    use std::ffi::c_void;

    pub(crate) type Handle = *mut c_void;
    pub(crate) const PAGE_WRITECOPY: u32 = 0x08;
    pub(crate) const FILE_MAP_COPY: u32 = 0x01;

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(crate) fn CreateFileMappingW(file: Handle, attributes: *mut c_void, protect: u32, size_high: u32, size_low: u32, name: *const u16) -> Handle;
        pub(crate) fn MapViewOfFile(mapping: Handle, access: u32, offset_high: u32, offset_low: u32, bytes: usize) -> *mut c_void;
        pub(crate) fn UnmapViewOfFile(base: *const c_void) -> i32;
        pub(crate) fn CloseHandle(handle: Handle) -> i32;
        fn AddVectoredExceptionHandler(first: u32, handler: extern "system" fn(*const Pointers) -> i32) -> *mut c_void;
        fn GetStdHandle(which: u32) -> Handle;
        fn WriteFile(file: Handle, buffer: *const c_void, bytes: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn TerminateProcess(process: Handle, code: u32) -> i32;
    }

    /// `EXCEPTION_RECORD`.
    #[repr(C)]
    struct Record {
        code: u32,
        flags: u32,
        next: *const Record,
        address: *const c_void,
        parameters: u32,
        /// For access violations and in-page errors: read or write, then the data address.
        information: [usize; 15],
    }

    /// `EXCEPTION_POINTERS`.
    #[repr(C)]
    pub(crate) struct Pointers {
        record: *const Record,
        context: *const c_void,
    }

    /// `EXCEPTION_IN_PAGE_ERROR`: a mapped page could not be read.
    const IN_PAGE_ERROR: u32 = 0xC000_0006;
    /// `EXCEPTION_ACCESS_VIOLATION` (Wine raises it for a mapping its host file shrank under).
    const ACCESS_VIOLATION: u32 = 0xC000_0005;

    static VIEWS: super::views::ViewTable = super::views::ViewTable::new();

    /// Records a mapped view.
    pub(crate) fn add_view(start: usize, len: usize) {
        VIEWS.add(start, len);
    }

    /// Forgets a view recorded by [`add_view`].
    pub(crate) fn remove_view(start: usize) {
        VIEWS.remove(start);
    }

    /// `STD_ERROR_HANDLE` (-12).
    const STD_ERROR: u32 = (-12i32).cast_unsigned();

    /// Windows refuses to shorten a file while a view of it is mapped (`SetEndOfFile` fails),
    /// so a mapped input cannot shrink as on Unix; reading one of its pages can still fail
    /// (a network share gone, a removed drive), which raises `EXCEPTION_IN_PAGE_ERROR`: the
    /// process would end with no message. Where the faulting address is in a mapped input,
    /// this removes temporary outputs, reports the error, and exits with status 1, as a failed
    /// read would; other exceptions go on to the usual handling.
    extern "system" fn on_in_page_error(pointers: *const Pointers) -> i32 {
        const MESSAGE: &[u8] = b"ndelta: an input file could not be read (it changed, or its device or share failed)\n";
        if pointers.is_null() {
            return 0; // EXCEPTION_CONTINUE_SEARCH
        }
        // SAFETY: `pointers` is non-null and valid during the vectored handler call.
        #[allow(unsafe_code)]
        let record = unsafe { (*pointers).record };
        if record.is_null() {
            return 0;
        }
        // SAFETY: `record` is non-null and valid during the vectored handler call.
        #[allow(unsafe_code)]
        let record = unsafe { &*record };
        // Check exception code and parameter count before reading `information[1]`.
        if !matches!(record.code, IN_PAGE_ERROR | ACCESS_VIOLATION) || record.parameters < 2 || !VIEWS.contains(record.information[1]) {
            return 0; // EXCEPTION_CONTINUE_SEARCH
        }
        super::temps::remove_all();
        let mut written = 0u32;
        #[allow(clippy::cast_possible_truncation)]
        let length = MESSAGE.len() as u32;
        // SAFETY: the standard error handle (or an invalid one, which `WriteFile` refuses).
        #[allow(unsafe_code)]
        let stderr = unsafe { GetStdHandle(STD_ERROR) };
        // SAFETY: writes a static buffer to that handle.
        #[allow(unsafe_code)]
        unsafe {
            WriteFile(stderr, MESSAGE.as_ptr().cast(), length, &raw mut written, std::ptr::null_mut());
        }
        // SAFETY: the pseudo handle of this process.
        #[allow(unsafe_code)]
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: ends the process at once (no unwinding or DLL notifications from inside the
        // exception).
        #[allow(unsafe_code)]
        unsafe {
            TerminateProcess(process, 1);
        }
        0
    }

    /// Installs the in-page error handler, once.
    pub(crate) fn catch_in_page_errors() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: `on_in_page_error` has the signature a vectored handler needs.
            #[allow(unsafe_code)]
            unsafe {
                AddVectoredExceptionHandler(1, on_in_page_error);
            }
        });
    }
}

/// A base file mapped copy-on-write: decoding may rewrite it in place (filters), and reading
/// it into memory first took a fifth of a level 0 decode (zstd maps its base too). 64-bit Unix
/// (`mmap`) and 64-bit Windows (`MapViewOfFile` with `FILE_MAP_COPY`).
#[cfg(all(any(unix, windows), target_pointer_width = "64"))]
pub(crate) struct Mapped {
    data: *mut u8,
    len: usize,
    /// The file mapping object behind the view.
    #[cfg(all(windows, target_pointer_width = "64"))]
    mapping: win::Handle,
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Mapped {
    /// Maps `file`, `len` bytes long.
    fn from_file(file: &fs::File, len: u64) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let len = usize::try_from(len).map_err(|_| io::Error::other("too large to map"))?;
        if len == 0 {
            return Ok(Self { data: std::ptr::NonNull::dangling().as_ptr(), len });
        }
        unix::catch_sigbus();
        // SAFETY: a private mapping of an open file; writes stay in this process. The file
        // shrinking meanwhile raises SIGBUS, which `catch_sigbus` turns into an error exit.
        let data = unsafe {
            unix::mmap(
                std::ptr::null_mut(),
                len,
                unix::PROT_READ | unix::PROT_WRITE,
                unix::MAP_PRIVATE | unix::MAP_NORESERVE,
                file.as_raw_fd(),
                0,
            )
        };
        if data == unix::FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { data: data.cast(), len })
    }

}

#[cfg(all(any(unix, windows), target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Mapped {
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: `data` maps `len` bytes (or is dangling for 0), readable and writable, for
        // as long as `self` lives.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.len) }
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Mapped {
    /// Maps `file`, `len` bytes long.
    fn from_file(file: &fs::File, len: u64) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        let len = usize::try_from(len).map_err(|_| io::Error::other("too large to map"))?;
        if len == 0 {
            return Ok(Self { data: std::ptr::NonNull::dangling().as_ptr(), len, mapping: std::ptr::null_mut() });
        }
        win::catch_in_page_errors();
        // SAFETY: a copy-on-write view of an open file (the mapping keeps it open); writes stay
        // in this process. Pages that cannot be read raise an exception `catch_in_page_errors`
        // turns into an error exit.
        let mapping = unsafe {
            win::CreateFileMappingW(file.as_raw_handle().cast(), std::ptr::null_mut(), win::PAGE_WRITECOPY, 0, 0, std::ptr::null())
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: maps `len` bytes through the mapping object just made; if the file shrank
        // between `metadata()` and `CreateFileMappingW`, `MapViewOfFile` fails with null rather
        // than returning a shorter view than `len`.
        let data = unsafe { win::MapViewOfFile(mapping, win::FILE_MAP_COPY, 0, 0, len) };
        if data.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: closes the mapping object made above, which nothing else uses.
            unsafe {
                win::CloseHandle(mapping);
            }
            return Err(error);
        }
        win::add_view(data as usize, len);
        Ok(Self { data: data.cast(), len, mapping })
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len > 0 {
            win::remove_view(self.data as usize);
            // SAFETY: unmaps the view made in `open`.
            unsafe {
                win::UnmapViewOfFile(self.data.cast());
            }
            // SAFETY: closes the mapping object made in `open`; the view is gone.
            unsafe {
                win::CloseHandle(self.mapping);
            }
        }
    }
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: unmaps exactly the mapping made in `open`.
            unsafe {
                unix::munmap(self.data.cast(), self.len);
            }
        }
    }
}

/// An input: mapped from `MAP_MIN` bytes on (where possible), else read (stdin is read).
pub(crate) enum Input {
    Read(Vec<u8>),
    #[cfg(all(any(unix, windows), target_pointer_width = "64"))]
    Mapped(Mapped),
}

impl Input {
    /// How it was taken in (for `-vv`).
    pub(crate) const fn how(&self) -> &'static str {
        match self {
            Self::Read(_) => "read",
            #[cfg(all(any(unix, windows), target_pointer_width = "64"))]
            Self::Mapped(_) => "mapped",
        }
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        match self {
            Self::Read(data) => data,
            #[cfg(all(any(unix, windows), target_pointer_width = "64"))]
            Self::Mapped(mapped) => mapped.bytes(),
        }
    }
}

/// Whether this target maps files of `MAP_MIN` bytes or more instead of reading them whole.
pub(crate) const CAN_MAP: bool = cfg!(all(any(unix, windows), target_pointer_width = "64"));

/// Files below this size are read: mapping them cost more than copying (documents of 20–70
/// KB decoded 3% slower, 2026-10). Re-measured 2026-10-29 at level 2 (36 pairs, fonts, images,
/// documents, source): from 64 KiB mapping pays (base 64–256 KiB decode 4% faster, 256 KiB–1
/// MiB 14%: the copy's page faults; encode 0.4–1.5% faster), below it neither way.
pub(crate) const MAP_MIN: u64 = 64 << 10;

/// Decodes the delta `file` against `base` into `sink`: the output's length. A delta file of
/// `MAP_MIN` bytes or more is mapped: decoded where it is, not read into memory, and its parts
/// given back once read (`malloc::release`).
///
/// The sink and the stream are trait objects, one type for every caller (stdin too): each
/// generic decoder is built once (the CLI's binary +25 KB with one instance per type).
pub(crate) fn decode_file(base: &mut [u8], file: &fs::File, sink: Box<dyn Write + '_>, options: ndelta::DecodeOptions) -> io::Result<u64> {
    #[cfg(all(any(unix, windows), target_pointer_width = "64"))]
    {
        let meta = file.metadata()?;
        if meta.is_file() && meta.len() >= MAP_MIN {
            let mut mapped = Mapped::from_file(file, meta.len())?;
            let delta = mapped.bytes();
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            let _release = malloc::MappedDelta::new(delta);
            return ndelta::decode_mapped_mut(base, delta, sink, options);
        }
    }
    decode_stream(base, Box::new(io::BufReader::new(file)), sink, options)
}

/// [`ndelta::decode_stream_mut`] of a delta read as it comes (a small file, or stdin).
pub(crate) fn decode_stream(base: &mut [u8], delta: Box<dyn io::Read + '_>, sink: Box<dyn Write + '_>, options: ndelta::DecodeOptions) -> io::Result<u64> {
    ndelta::decode_stream_mut(base, delta, sink, options)
}

/// `path` opened, and its length from the open file (one path lookup: a separate stat walked
/// the path again, a twentieth of a fresh 21-record history read's cycles) if it is a regular
/// file. A pipe, a process substitution (`<(cmd)`) or a device has no length to trust (0 for a
/// pipe): it is read to its end, never mapped.
pub(crate) fn open_input(path: &Path) -> io::Result<(fs::File, Option<u64>)> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    let len = meta.is_file().then_some(meta.len());
    Ok((file, len))
}

/// The input `file` (`len` bytes if a regular file), mapped or read.
pub(crate) fn input_from(file: &fs::File, len: Option<u64>) -> io::Result<Input> {
    #[cfg(all(any(unix, windows), target_pointer_width = "64"))]
    if let Some(len) = len.filter(|&len| len >= MAP_MIN) {
        return Mapped::from_file(file, len).map(Input::Mapped);
    }
    read_from(file, len).map(Input::Read)
}

/// The contents of `file` (`len` bytes if known), read to its end; out of memory where its
/// length cannot be held (on 32-bit targets a file of 2 GiB, which may be sparse, panicked with
/// "capacity overflow" before a byte was read: council round 14, Sol M2).
pub(crate) fn read_from(mut file: &fs::File, len: Option<u64>) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    data.try_reserve_exact(len.and_then(|len| usize::try_from(len).ok()).unwrap_or(0))?;
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// Renames `from` to `to` only where nothing is at `to` (else an `AlreadyExists` error, `from`
/// left): an output that did not exist when the run began is not put over a file made meanwhile
/// (council round 5: Sol M2). In one step where the system offers it (Linux
/// `renameat2(RENAME_NOREPLACE)`, Apple `renamex_np(RENAME_EXCL)`, Windows `MoveFileExW` without
/// replacing), else where the file system refuses that, a hard link then `from` removed; where
/// neither works (a file system without either), a look just before the rename. `Some` error:
/// put in place by a hard link, but `from`, a second name of it now, could not be removed.
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<Option<io::Error>> {
    match no_replace::rename(from, to) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {}
        done => return done.map(|()| None),
    }
    link_or_look(from, to, &FILE_SYSTEM)
}

/// The file system calls [`link_or_look`] makes (a test's own in its tests).
struct Calls {
    link: fn(&Path, &Path) -> io::Result<()>,
    remove: fn(&Path) -> io::Result<()>,
    look: fn(&Path) -> io::Result<()>,
    rename: fn(&Path, &Path) -> io::Result<()>,
}

const FILE_SYSTEM: Calls = Calls {
    link: |from, to| fs::hard_link(from, to),
    remove: |path| fs::remove_file(path),
    look: |path| fs::symlink_metadata(path).map(drop),
    rename: |from, to| fs::rename(from, to),
};

/// [`rename_new`] where the system's rename that does not replace is refused. A link refused
/// because a file is missing (`from`, or the folder) is that error: there is nothing to put in
/// place. The rename runs only where the look finds nothing at `to`: a look that fails otherwise
/// is the error, `to` left (council round 6: Sol M2).
fn link_or_look(from: &Path, to: &Path, calls: &Calls) -> io::Result<Option<io::Error>> {
    match (calls.link)(from, to) {
        // `from` is now a second name of `to`: removed, else its error given back.
        Ok(()) => return Ok((calls.remove)(from).err()),
        Err(e) if matches!(e.kind(), io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound) => return Err(e),
        Err(_) => {}
    }
    match (calls.look)(to) {
        Ok(()) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (calls.rename)(from, to).map(|()| None),
        Err(e) => Err(e),
    }
}

/// `path` NUL-terminated in `buf` where it fits, as std's own file calls make it (a heap copy
/// cost each published file ~900 instructions more than the rename it replaced), else on the
/// heap; one with a NUL inside is refused.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn c_path<'a>(path: &Path, buf: &'a mut [u8; 512]) -> io::Result<std::borrow::Cow<'a, std::ffi::CStr>> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    if let Some(room) = buf.get_mut(..=bytes.len()) {
        room[..bytes.len()].copy_from_slice(bytes);
        room[bytes.len()] = 0;
        let room: &'a [u8] = room;
        return std::ffi::CStr::from_bytes_with_nul(room).map(std::borrow::Cow::Borrowed).map_err(|_| io::ErrorKind::InvalidInput.into());
    }
    Ok(std::borrow::Cow::Owned(std::ffi::CString::new(bytes)?))
}

/// The system's rename that does not replace, by the libc that every build links (`syscall`, not
/// glibc 2.28's `renameat2`). The architectures without a number here use the fallbacks.
#[cfg(target_os = "linux")]
mod no_replace {
    use std::ffi::c_long;
    use std::io;
    use std::path::Path;

    #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
    const RENAMEAT2: Option<c_long> = Some(316);
    #[cfg(target_arch = "x86")]
    const RENAMEAT2: Option<c_long> = Some(353);
    #[cfg(target_arch = "arm")]
    const RENAMEAT2: Option<c_long> = Some(382);
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64", target_arch = "loongarch64"))]
    const RENAMEAT2: Option<c_long> = Some(276);
    #[cfg(not(any(
        all(target_arch = "x86_64", target_pointer_width = "64"),
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )))]
    const RENAMEAT2: Option<c_long> = None;
    /// Whether the system call is made here (else `rename` is `Unsupported`).
    #[cfg(test)]
    pub(super) const SUPPORTED: bool = RENAMEAT2.is_some();
    const AT_FDCWD: c_long = -100;
    const RENAME_NOREPLACE: c_long = 1;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let Some(number) = RENAMEAT2 else { return Err(io::ErrorKind::Unsupported.into()) };
        let (mut a, mut b) = ([0; 512], [0; 512]);
        let (from, to) = (super::c_path(from, &mut a)?, super::c_path(to, &mut b)?);
        // SAFETY: renameat2 reads two NUL-terminated paths that live through the call.
        #[allow(unsafe_code)]
        let done = unsafe { syscall(number, AT_FDCWD, from.as_ptr(), AT_FDCWD, to.as_ptr(), RENAME_NOREPLACE) };
        if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(target_vendor = "apple")]
mod no_replace {
    use std::ffi::{c_char, c_int, c_uint};
    use std::io;
    use std::path::Path;

    #[cfg(test)]
    pub(super) const SUPPORTED: bool = true;
    const RENAME_EXCL: c_uint = 4;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }

    pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (mut a, mut b) = ([0; 512], [0; 512]);
        let (from, to) = (super::c_path(from, &mut a)?, super::c_path(to, &mut b)?);
        // SAFETY: reads two NUL-terminated paths that live through the call.
        #[allow(unsafe_code)]
        let done = unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) };
        if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(windows)]
mod no_replace {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[cfg(test)]
    pub(super) const SUPPORTED: bool = true;

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }

    /// `path` as UTF-16 ending in its one NUL (none inside: it would cut the name short).
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let units: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if units[..units.len() - 1].contains(&0) { Err(io::ErrorKind::InvalidInput.into()) } else { Ok(units) }
    }

    /// Without `MOVEFILE_REPLACE_EXISTING`: an existing `to` fails (`ERROR_ALREADY_EXISTS`).
    pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: reads two NUL-terminated UTF-16 paths that live through the call.
        #[allow(unsafe_code)]
        let done = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
        if done != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
mod no_replace {
    #[cfg(test)]
    pub(super) const SUPPORTED: bool = false;

    pub(super) fn rename(_: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// A name taken meanwhile is not replaced, by the system's rename or by its fallback (council
/// round 5: Sol M2).
#[cfg(test)]
mod rename_new_tests {
    #![allow(clippy::unwrap_used)]
    use super::{Calls, FILE_SYSTEM, link_or_look, rename_new};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ndelta-rename-new-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Whether the system's rename that does not replace works in `dir`: made here, and not
    /// refused by the kernel, a sandbox or the file system (else told; `rename_new` falls back)
    /// (council round 7: Sol L3). Any other error is the call's own, and fails the test (council
    /// round 8: Opus L1: a broken call was a skip, every publish then on the fallback).
    pub(super) fn native_here(dir: &Path) -> bool {
        let (a, b) = (dir.join("native-a"), dir.join("native-b"));
        fs::write(&a, b"probe").unwrap();
        let done = if super::no_replace::SUPPORTED { super::no_replace::rename(&a, &b) } else { Err(io::ErrorKind::Unsupported.into()) };
        let _ = (fs::remove_file(&a), fs::remove_file(&b));
        match done {
            Ok(()) => true,
            Err(e) if refused(&e) => {
                eprintln!("skipped: the system's rename that does not replace, in {} ({e})", dir.display());
                false
            }
            Err(e) => panic!("the system's rename that does not replace, in {}: {e}", dir.display()),
        }
    }

    /// The errors of a system that refuses the call: none made here (`Unsupported`), or `ENOSYS`
    /// (a kernel without it, a sandbox), `EPERM` (a sandbox's filter), `EINVAL` (a file system
    /// without the flag; on Apple systems `ENOTSUP`).
    fn refused(e: &io::Error) -> bool {
        #[cfg(target_os = "linux")]
        const REFUSED: &[i32] = &[38, 1, 22];
        #[cfg(target_vendor = "apple")]
        const REFUSED: &[i32] = &[78, 1, 22, 45];
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        const REFUSED: &[i32] = &[];
        e.raw_os_error().map_or(e.kind() == io::ErrorKind::Unsupported, |code| REFUSED.contains(&code))
    }

    /// Whether `dir`'s file system makes hard links (FAT and exFAT do not; else told).
    fn links_here(dir: &Path) -> bool {
        let (a, b) = (dir.join("link-a"), dir.join("link-b"));
        fs::write(&a, b"probe").unwrap();
        let done = fs::hard_link(&a, &b);
        let _ = (fs::remove_file(&a), fs::remove_file(&b));
        done.inspect_err(|e| eprintln!("skipped: hard links, in {} ({e})", dir.display())).is_ok()
    }

    #[test]
    fn a_name_taken_is_left() {
        let dir = scratch("taken");
        let (from, to) = (dir.join("from"), dir.join("to"));
        let mut renames: Vec<fn(&Path, &Path) -> io::Result<()>> =
            vec![|from, to| rename_new(from, to).map(|left| assert!(left.is_none())), |from, to| link_or_look(from, to, &FILE_SYSTEM).map(|left| assert!(left.is_none()))];
        // The system's own call too, where there is one (its number, not a fallback, does it).
        if native_here(&dir) {
            renames.push(super::no_replace::rename);
        }
        for rename in renames {
            fs::write(&from, b"new").unwrap();
            fs::write(&to, b"taken").unwrap();
            assert_eq!(rename(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&from).unwrap(), b"new");
            assert_eq!(fs::read(&to).unwrap(), b"taken");
            fs::remove_file(&to).unwrap();
            rename(&from, &to).unwrap();
            assert!(!from.exists());
            assert_eq!(fs::read(&to).unwrap(), b"new");
            fs::remove_file(&to).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Where hard links are refused, only a look that finds no file lets the rename run: a look
    /// that fails otherwise leaves the name and is the error (council round 6: Sol M2). A link
    /// refused because `from` is missing is that error, not a name taken.
    #[test]
    fn only_a_name_seen_free_is_taken() {
        let dir = scratch("look");
        let (from, to) = (dir.join("from"), dir.join("to"));
        let unlinked = Calls { link: |_, _| Err(io::ErrorKind::Unsupported.into()), ..FILE_SYSTEM };
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"taken").unwrap();
        let failed = Calls { look: |_| Err(io::Error::other("the look failed")), ..unlinked };
        let e = link_or_look(&from, &to, &failed).unwrap_err();
        assert_eq!((e.kind(), e.to_string()), (io::ErrorKind::Other, "the look failed".to_owned()));
        assert_eq!(fs::read(&from).unwrap(), b"new");
        assert_eq!(fs::read(&to).unwrap(), b"taken");
        assert_eq!(link_or_look(&from, &to, &unlinked).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        fs::remove_file(&to).unwrap();
        assert!(link_or_look(&from, &to, &unlinked).unwrap().is_none());
        assert_eq!(fs::read(&to).unwrap(), b"new");
        // `from` gone, `to` there: the missing file, by each way, as the link tells it (a sandbox
        // that refuses every link cannot; a file system without links, such as FAT, can).
        assert!(!from.exists());
        if links_here(&dir) {
            assert_eq!(link_or_look(&from, &to, &FILE_SYSTEM).unwrap_err().kind(), io::ErrorKind::NotFound);
            assert_eq!(rename_new(&from, &to).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        assert_eq!(fs::read(&to).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A hard link made, `from` (now a second name of `to`) not removed: put in place, and the
    /// removal's error given back, not dropped (council round 6: Sol L4). The link is a copy here:
    /// the file system may make no hard links (council round 7: Sol L3).
    #[test]
    fn a_name_left_after_the_link_is_told() {
        let dir = scratch("left");
        let (from, to) = (dir.join("from"), dir.join("to"));
        fs::write(&from, b"new").unwrap();
        let kept = Calls { link: |from, to| fs::copy(from, to).map(drop), remove: |_| Err(io::ErrorKind::PermissionDenied.into()), ..FILE_SYSTEM };
        let left = link_or_look(&from, &to, &kept).unwrap();
        assert_eq!(left.map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert_eq!(fs::read(&from).unwrap(), b"new");
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// The system call's paths: on the stack where they fit, else on the heap (both renamed), one
/// with a NUL inside refused.
#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod c_path_tests {
    #![allow(clippy::unwrap_used)]
    use std::borrow::Cow;
    use std::path::Path;

    #[test]
    fn paths_on_the_stack_or_the_heap() {
        let mut buf = [0xff; 512];
        for len in [0, 1, 511] {
            let name = "a".repeat(len);
            let c = super::c_path(Path::new(&name), &mut buf).unwrap();
            assert!(matches!(c, Cow::Borrowed(_)), "{len}");
            assert_eq!(c.to_bytes(), name.as_bytes());
        }
        for len in [512, 5000] {
            let name = "a".repeat(len);
            let c = super::c_path(Path::new(&name), &mut buf).unwrap();
            assert!(matches!(c, Cow::Owned(_)), "{len}");
            assert_eq!(c.to_bytes(), name.as_bytes());
        }
        for name in ["a\0b", "\0", &format!("{}\0", "a".repeat(600))] {
            assert_eq!(super::c_path(Path::new(name), &mut buf).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        }
        // A rename whose paths are past the buffer (folders nested past 512 bytes).
        let mut dir = std::env::temp_dir().join(format!("ndelta-c-path-{}", std::process::id()));
        let top = dir.clone();
        let _ = std::fs::remove_dir_all(&top);
        while dir.as_os_str().len() < 600 {
            dir.push("x".repeat(60));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("from"), dir.join("to"));
        // By the system call where it is made and works, else by the fallback (council round 6:
        // Sol L6; round 7: Sol L3).
        let rename: fn(&Path, &Path) -> std::io::Result<()> =
            if super::rename_new_tests::native_here(&dir) { super::no_replace::rename } else { |from, to| super::rename_new(from, to).map(drop) };
        std::fs::write(&from, b"new").unwrap();
        rename(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        std::fs::write(&from, b"again").unwrap();
        assert_eq!(rename(&from, &to).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&top).unwrap();
    }
}

/// The temporary outputs now being written, removed when the process is ended by a signal
/// (SIGINT, SIGTERM, SIGHUP; SIGBUS from a shrinking input) so that none is left beside the
/// target. Each is held as a C string in a fixed slot, which the handler reads without
/// allocating or locking (`unlink` is async-signal-safe). The handlers are installed when the
/// first temporary file is, so runs that write no file pay nothing.
#[cfg(unix)]
pub(crate) mod temps {
    use std::cell::UnsafeCell;
    use std::ffi::{c_char, c_int, c_void};
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, Ordering};

    /// Slots a chunk holds (outputs written at once: one, or one per `--list` worker; more
    /// chunks are added as needed, never freed), and a slot's length (`PATH_MAX`).
    const SLOTS: usize = 16;
    const LEN: usize = 4096;
    const FREE: u8 = 0;
    const WRITING: u8 = 1;
    const LIVE: u8 = 2;
    const UNLINKING: u8 = 3;

    /// Set first thing when a signal or panic begins tearing down temporary outputs, so no worker
    /// creates or keeps a new temporary file after `remove_all` started scanning.
    static EXITING: AtomicBool = AtomicBool::new(false);

    /// A chunk of slots, and the next one (null at the end). The handler walks the chunks
    /// without allocating or locking: a chunk is linked in whole, once, and stays.
    struct Chunk {
        state: [AtomicU8; SLOTS],
        paths: [UnsafeCell<[u8; LEN]>; SLOTS],
        next: AtomicPtr<Chunk>,
    }

    // SAFETY: a slot's bytes are written only by the thread that claimed it (FREE -> WRITING),
    // and read by `remove_all` only after moving it from LIVE to UNLINKING (so `remove`, which
    // only frees LIVE slots, cannot release it while `unlink` reads it).
    #[allow(unsafe_code)]
    unsafe impl Sync for Chunk {}

    impl Chunk {
        // 64 KiB: built in place in `FIRST`, else on the stack once and moved into its box.
        #[allow(clippy::large_stack_arrays)]
        const fn new() -> Self {
            Self {
                state: [const { AtomicU8::new(FREE) }; SLOTS],
                paths: [const { UnsafeCell::new([0; LEN]) }; SLOTS],
                next: AtomicPtr::new(std::ptr::null_mut()),
            }
        }
    }

    static FIRST: Chunk = Chunk::new();

    /// The chunks, first to last.
    fn chunks() -> impl Iterator<Item = &'static Chunk> {
        let mut at: *const Chunk = &raw const FIRST;
        std::iter::from_fn(move || {
            // SAFETY: `at` is null or a chunk that lives forever (`FIRST`, or leaked).
            #[allow(unsafe_code)]
            let chunk = unsafe { at.as_ref() }?;
            at = chunk.next.load(Ordering::Acquire);
            Some(chunk)
        })
    }

    /// A free slot claimed (WRITING), as its chunk and index, and its number in all chunks;
    /// a chunk is added where every slot is taken.
    fn claim() -> (&'static Chunk, usize, usize) {
        loop {
            for (n, chunk) in chunks().enumerate() {
                if let Some(k) = (0..SLOTS).find(|&k| chunk.state[k].compare_exchange(FREE, WRITING, Ordering::Acquire, Ordering::Relaxed).is_ok()) {
                    return (chunk, k, n * SLOTS + k);
                }
            }
            let fresh: &'static mut Chunk = Box::leak(Box::new(Chunk::new()));
            let mut tail = chunks().last().unwrap_or(&FIRST);
            while let Err(next) = tail.next.compare_exchange(std::ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
                #[allow(unsafe_code)]
                // SAFETY: another thread linked a chunk in: it lives forever.
                let next = unsafe { &*next };
                tail = next;
            }
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn sigaction(signum: c_int, act: *const c_void, oldact: *mut c_void) -> c_int;
        fn signal(signum: c_int, handler: usize) -> usize;
        fn raise(signum: c_int) -> c_int;
        fn unlink(path: *const c_char) -> c_int;
        fn _exit(status: c_int) -> !;
    }

    const SIG_DFL: usize = 0;
    const SIG_IGN: usize = 1;
    const SIGHUP: c_int = 1;
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;

    /// Word offset of `sa_handler` in `struct sigaction`: 0 on every Unix except Linux MIPS,
    /// where `sa_flags` precedes `sa_handler`.
    #[cfg(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6"))]
    const HANDLER_WORD: usize = 1;
    #[cfg(not(any(target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6")))]
    const HANDLER_WORD: usize = 0;

    /// Reserves a slot for `path` (absolute or relative to the working directory, which the tool
    /// never changes) and installs the signal handlers before creating the file. The slot stays in
    /// `WRITING` until [`activate`] marks it `LIVE` after `create_new` succeeds, so `remove_all`
    /// never unlinks a pre-existing file that this process did not create. Fails with
    /// `Interrupted` if teardown has already begun.
    pub(crate) fn reserve(path: &Path) -> io::Result<Option<usize>> {
        use std::os::unix::ffi::OsStrExt;
        if EXITING.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        install();
        let bytes = path.as_os_str().as_bytes();
        if bytes.len() >= LEN || bytes.contains(&0) {
            return Ok(None);
        }
        let (chunk, k, slot) = claim();
        // SAFETY: this thread claimed the slot (WRITING): no other thread writes it, and
        // `remove_all` reads it only after taking it from LIVE to UNLINKING.
        #[allow(unsafe_code)]
        let buf = unsafe { &mut *chunk.paths[k].get() };
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()] = 0;
        if EXITING.load(Ordering::Acquire) {
            chunk.state[k].store(FREE, Ordering::Release);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(Some(slot))
    }

    /// Marks a reserved slot `LIVE` after `create_new` succeeded. Re-checks `EXITING` with
    /// `SeqCst` ordering paired with `remove_all`: either `remove_all` sees `LIVE` and unlinks the
    /// file, or this call sees `EXITING` and returns `Interrupted` so the caller unlinks it.
    pub(crate) fn activate(slot: Option<usize>) -> io::Result<()> {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            chunk.state[n % SLOTS].store(LIVE, Ordering::SeqCst);
        }
        if EXITING.load(Ordering::SeqCst) {
            remove(slot);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(())
    }

    /// Releases a reserved (`WRITING`) slot when `create_new` failed.
    pub(crate) fn cancel(slot: Option<usize>) {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            chunk.state[n % SLOTS].store(FREE, Ordering::Release);
        }
    }

    /// Forgets the path in `slot` (its file was renamed into place or removed). Only a `LIVE`
    /// slot is returned to `FREE`: if `remove_all` already moved it to `UNLINKING`, it stays
    /// claimed so no concurrent `reserve` can overwrite its bytes while `unlink` reads them.
    pub(crate) fn remove(slot: Option<usize>) {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            let _ = chunk.state[n % SLOTS].compare_exchange(LIVE, FREE, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Removes every recorded file (from a signal handler: no allocation, no locks).
    pub(crate) fn remove_all() {
        EXITING.store(true, Ordering::SeqCst);
        for chunk in chunks() {
            for (k, state) in chunk.state.iter().enumerate() {
                if state.compare_exchange(LIVE, UNLINKING, Ordering::SeqCst, Ordering::Acquire).is_ok() {
                    // SAFETY: this call owns the transition LIVE -> UNLINKING, so `remove`
                    // cannot free the slot and no thread can write `paths[k]` while `unlink`
                    // reads the NUL-terminated path.
                    #[allow(unsafe_code)]
                    unsafe {
                        unlink(chunk.paths[k].get().cast::<c_char>());
                    }
                }
            }
        }
    }

    /// Ends the process by `sig`, its temporary files removed, so the parent sees signal death
    /// (`WIFSIGNALED`) rather than an exit status.
    extern "C" fn on_signal(sig: c_int) {
        EXITING.store(true, Ordering::SeqCst);
        remove_all();
        // SAFETY: `signal` is async-signal-safe; restoring `SIG_DFL` lets `raise` end the
        // process by `sig`.
        #[allow(unsafe_code)]
        unsafe {
            signal(sig, SIG_DFL);
        }
        // SAFETY: `raise` is async-signal-safe. Where `signal()` blocks `sig` during the
        // handler (glibc, macOS), `raise` leaves it pending and returning from the handler
        // unblocks and delivers it with `SIG_DFL` at once.
        #[allow(unsafe_code)]
        let raised = unsafe { raise(sig) };
        if raised != 0 {
            // SAFETY: ends the process at once (async-signal-safe).
            #[allow(unsafe_code)]
            unsafe {
                _exit(128 + sig);
            }
        }
    }

    /// Held by the tests of the slots, and by any other test with a live slot: `remove_all` unlinks
    /// every live file and makes `reserve` fail for a moment (council round 7: a live temporary
    /// name of another test's was removed while it was checked).
    #[cfg(test)]
    pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// More outputs at once than a chunk holds (a `--list` run on many cores) all get a slot,
    /// each its own, and are forgotten again.
    #[cfg(test)]
    #[test]
    fn slots_grow_past_a_chunk() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let paths: Vec<std::path::PathBuf> = (0..3 * SLOTS + 5).map(|k| format!("ndelta-no-such-temp-{k}").into()).collect();
        let slots: Vec<usize> = paths
            .iter()
            .map(|p| {
                let slot = reserve(p).expect("not exiting").expect("a slot");
                activate(Some(slot)).expect("activated");
                slot
            })
            .collect();
        let mut distinct = slots.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), slots.len());
        assert!(chunks().count() >= 4);
        for &slot in &slots {
            remove(Some(slot));
        }
        assert!(chunks().all(|c| c.state.iter().all(|s| s.load(Ordering::Acquire) != LIVE)));
    }

    /// A slot claimed by `remove_all` (UNLINKING) is not freed by a racing `remove`, so no
    /// concurrent `reserve` can overwrite its path while `unlink` reads it (release review RB-5).
    #[cfg(test)]
    #[test]
    fn remove_does_not_free_an_unlinking_slot() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = reserve(Path::new("ndelta-no-such-unlinking-temp")).expect("not exiting").expect("a slot");
        activate(Some(slot)).expect("activated");
        let chunk = chunks().nth(slot / SLOTS).expect("chunk");
        let state = &chunk.state[slot % SLOTS];
        assert_eq!(state.compare_exchange(LIVE, UNLINKING, Ordering::AcqRel, Ordering::Acquire), Ok(LIVE));
        remove(Some(slot));
        assert_eq!(state.load(Ordering::Acquire), UNLINKING);
        // Release the test slot so subsequent unit tests can reuse it.
        state.store(FREE, Ordering::Release);
    }

    /// `remove_all` (what the signal handlers call) unlinks the file of a `LIVE` slot through the
    /// path stored in it, and leaves the slot `UNLINKING`. (Under Miri, with isolation disabled,
    /// this runs the unsafe read of the stored path.)
    #[cfg(test)]
    #[test]
    fn remove_all_unlinks_the_live_files() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = std::env::temp_dir().join(format!("ndelta-temps-remove-all-{}", std::process::id()));
        std::fs::write(&path, b"temporary output").expect("write the temporary file");
        let slot = reserve(&path).expect("not exiting").expect("a slot");
        activate(Some(slot)).expect("activated");
        remove_all();
        let gone = !path.exists();
        let state = &chunks().nth(slot / SLOTS).expect("chunk").state[slot % SLOTS];
        let after = state.load(Ordering::Acquire);
        // Leave the table as the other tests expect it before asserting.
        state.store(FREE, Ordering::Release);
        EXITING.store(false, Ordering::SeqCst);
        let _ = std::fs::remove_file(&path);
        assert!(gone, "{} left behind", path.display());
        assert_eq!(after, UNLINKING);
    }

    /// Once `EXITING` is set, `reserve` and `activate` fail with `Interrupted`, and a `WRITING`
    /// slot reserved before `create_new` is never unlinked by `remove_all` (review SF-4, nit 5).
    #[cfg(test)]
    #[test]
    fn exiting_blocks_new_temps_and_writing_slot_is_not_unlinked() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let writing = reserve(Path::new("ndelta-no-such-writing-temp")).expect("not exiting").expect("a slot");
        let chunk = chunks().nth(writing / SLOTS).expect("chunk");
        assert_eq!(chunk.state[writing % SLOTS].load(Ordering::Acquire), WRITING);
        remove_all();
        assert!(EXITING.load(Ordering::Acquire));
        // A WRITING slot is not LIVE, so remove_all must leave it alone (not unlink a file we did
        // not create yet).
        assert_eq!(chunk.state[writing % SLOTS].load(Ordering::Acquire), WRITING);
        // Once exiting, both reserve and activate fail cleanly with Interrupted.
        assert_eq!(reserve(Path::new("ndelta-no-such-late-temp")).expect_err("exiting").kind(), io::ErrorKind::Interrupted);
        assert_eq!(activate(Some(writing)).expect_err("exiting").kind(), io::ErrorKind::Interrupted);
        assert_eq!(chunk.state[writing % SLOTS].load(Ordering::Acquire), FREE);
        EXITING.store(false, Ordering::SeqCst);
    }

    fn install() {
        #[repr(C, align(8))]
        struct OldAction([usize; 64]);

        static ONCE: std::sync::Once = std::sync::Once::new();
        // Miri cannot install signal handlers: without them its runs check the slots' unsafe
        // blocks (the tests above), which is all a test can reach anyway.
        if cfg!(miri) {
            return;
        }
        ONCE.call_once(|| {
            for sig in [SIGHUP, SIGINT, SIGTERM] {
                let mut old = OldAction([0; 64]);
                // SAFETY: `sigaction` with a null `act` only reads the current disposition into
                // `old`, whose 256+ byte aligned buffer exceeds `struct sigaction` on every Unix.
                #[allow(unsafe_code)]
                let rc = unsafe { sigaction(sig, std::ptr::null(), (&raw mut old).cast()) };
                if rc == 0 && old.0[HANDLER_WORD] == SIG_IGN {
                    continue;
                }
                // SAFETY: `on_signal` has the signature a signal handler needs.
                #[allow(unsafe_code)]
                let previous = unsafe { signal(sig, on_signal as extern "C" fn(c_int) as usize) };
                if previous == SIG_IGN {
                    // SAFETY: fallback restoring an inherited `SIG_IGN` if `sigaction` failed.
                    #[allow(unsafe_code)]
                    unsafe {
                        signal(sig, SIG_IGN);
                    }
                }
            }
        });
    }
}

/// A file's identity on Windows: its volume's serial number and its index there (the same for
/// every hard link to it, as Unix's device and inode), as `fs::metadata` reads them (a handle
/// that asks no access, so that a file is read whatever its permissions). `None` if it cannot be
/// opened.
#[cfg(windows)]
pub(crate) fn file_id(path: &Path) -> Option<(u32, u32, u32)> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    open_file_id(&fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).ok()?)
}

/// [`file_id`] of the open `file` (stdin's, council round 6: Sol M1); `None` where the system
/// gives none (a console).
#[cfg(windows)]
pub(crate) fn open_file_id(file: &fs::File) -> Option<(u32, u32, u32)> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    /// `BY_HANDLE_FILE_INFORMATION` (the three `FILETIME`s as pairs of words).
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        attributes: u32,
        times: [[u32; 2]; 3],
        volume_serial: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut Info) -> i32;
    }
    let mut info = Info::default();
    // SAFETY: the handle is open for the call, which writes one `Info`.
    #[allow(unsafe_code)]
    let done = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) };
    (done != 0).then_some((info.volume_serial, info.index_high, info.index_low))
}

/// Windows: the temporary outputs now being written, removed by a console control handler
/// (Ctrl+C, Ctrl+Break, the console closed) or by `win::on_in_page_error`. Lock-free fixed
/// UTF-16 slots (`DeleteFileW`) so the vectored exception handler can clean up without locking
/// or allocating.
#[cfg(windows)]
pub(crate) mod temps {
    use std::cell::UnsafeCell;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, Ordering};

    const SLOTS: usize = 16;
    const LEN: usize = 4096;
    const FREE: u8 = 0;
    const WRITING: u8 = 1;
    const LIVE: u8 = 2;
    const UNLINKING: u8 = 3;

    /// Set first thing when a console control event, in-page error, or panic begins tearing down
    /// temporary outputs, so no worker thread creates a new temporary file after `remove_all`
    /// started scanning.
    static EXITING: AtomicBool = AtomicBool::new(false);

    struct Chunk {
        state: [AtomicU8; SLOTS],
        paths: [UnsafeCell<[u16; LEN]>; SLOTS],
        next: AtomicPtr<Chunk>,
    }

    // SAFETY: a slot's UTF-16 buffer is written only by the thread that claimed it
    // (FREE -> WRITING), and read by `remove_all` only after moving it LIVE -> UNLINKING (so
    // `remove`, which only frees LIVE slots, cannot release it while `DeleteFileW` reads it).
    #[allow(unsafe_code)]
    unsafe impl Sync for Chunk {}

    impl Chunk {
        #[allow(clippy::large_stack_arrays)]
        const fn new() -> Self {
            Self {
                state: [const { AtomicU8::new(FREE) }; SLOTS],
                paths: [const { UnsafeCell::new([0; LEN]) }; SLOTS],
                next: AtomicPtr::new(std::ptr::null_mut()),
            }
        }
    }

    static FIRST: Chunk = Chunk::new();

    fn chunks() -> impl Iterator<Item = &'static Chunk> {
        let mut at: *const Chunk = &raw const FIRST;
        std::iter::from_fn(move || {
            // SAFETY: `at` is null or a chunk that lives forever (`FIRST`, or leaked).
            #[allow(unsafe_code)]
            let chunk = unsafe { at.as_ref() }?;
            at = chunk.next.load(Ordering::Acquire);
            Some(chunk)
        })
    }

    fn claim() -> (&'static Chunk, usize, usize) {
        loop {
            for (n, chunk) in chunks().enumerate() {
                if let Some(k) = (0..SLOTS).find(|&k| chunk.state[k].compare_exchange(FREE, WRITING, Ordering::Acquire, Ordering::Relaxed).is_ok()) {
                    return (chunk, k, n * SLOTS + k);
                }
            }
            let fresh: &'static mut Chunk = Box::leak(Box::new(Chunk::new()));
            let mut tail = chunks().last().unwrap_or(&FIRST);
            while let Err(next) = tail.next.compare_exchange(std::ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
                // SAFETY: another thread linked a chunk in; it lives forever.
                #[allow(unsafe_code)]
                let next = unsafe { &*next };
                tail = next;
            }
        }
    }

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
        fn DeleteFileW(path: *const u16) -> i32;
    }

    fn install() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: registers a handler with the signature Windows calls.
            #[allow(unsafe_code)]
            unsafe {
                SetConsoleCtrlHandler(Some(on_ctrl), 1);
            }
        });
    }

    /// Reserves a UTF-16 slot for `path` and installs the console control handler before
    /// `create_new`; stays in `WRITING` until [`activate`] marks it `LIVE`. Fails with
    /// `Interrupted` if teardown has already begun.
    pub(crate) fn reserve(path: &Path) -> io::Result<Option<usize>> {
        if EXITING.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        install();
        let mut units = [0u16; LEN];
        let mut len = 0usize;
        for u in path.as_os_str().encode_wide() {
            if u == 0 || len + 1 >= LEN {
                return Ok(None);
            }
            units[len] = u;
            len += 1;
        }
        let (chunk, k, slot) = claim();
        // SAFETY: this thread claimed the slot (WRITING): no other thread writes it, and
        // `remove_all` reads it only after taking it from LIVE to UNLINKING.
        #[allow(unsafe_code)]
        let buf = unsafe { &mut *chunk.paths[k].get() };
        buf[..len].copy_from_slice(&units[..len]);
        buf[len] = 0;
        if EXITING.load(Ordering::Acquire) {
            chunk.state[k].store(FREE, Ordering::Release);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(Some(slot))
    }

    /// Marks a reserved slot `LIVE` after `create_new` succeeded; fails with `Interrupted` if
    /// teardown began concurrently so the caller removes the file.
    pub(crate) fn activate(slot: Option<usize>) -> io::Result<()> {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            chunk.state[n % SLOTS].store(LIVE, Ordering::SeqCst);
        }
        if EXITING.load(Ordering::SeqCst) {
            remove(slot);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(())
    }

    /// Releases a reserved (`WRITING`) slot when `create_new` failed.
    pub(crate) fn cancel(slot: Option<usize>) {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            chunk.state[n % SLOTS].store(FREE, Ordering::Release);
        }
    }

    pub(crate) fn remove(slot: Option<usize>) {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            let _ = chunk.state[n % SLOTS].compare_exchange(LIVE, FREE, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Removes every recorded temporary file without locking or allocating.
    pub(crate) fn remove_all() {
        EXITING.store(true, Ordering::SeqCst);
        for chunk in chunks() {
            for (k, state) in chunk.state.iter().enumerate() {
                if state.compare_exchange(LIVE, UNLINKING, Ordering::SeqCst, Ordering::Acquire).is_ok() {
                    // SAFETY: this call owns LIVE -> UNLINKING, so `remove` cannot free the
                    // slot and no thread can write `paths[k]` while `DeleteFileW` reads it.
                    #[allow(unsafe_code)]
                    unsafe {
                        DeleteFileW(chunk.paths[k].get().cast::<u16>());
                    }
                }
            }
        }
    }

    /// Removes the temporary files and ends the process (status 130, as for Ctrl+C on Unix).
    extern "system" fn on_ctrl(_: u32) -> i32 {
        EXITING.store(true, Ordering::SeqCst);
        remove_all();
        std::process::exit(130)
    }
}

/// Elsewhere (WebAssembly): no signals to catch.
#[cfg(not(any(unix, windows)))]
pub(crate) mod temps {
    use std::io;
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) const fn reserve(_: &std::path::Path) -> io::Result<Option<usize>> {
        Ok(None)
    }
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) const fn activate(_: Option<usize>) -> io::Result<()> {
        Ok(())
    }
    pub(crate) const fn cancel(_: Option<usize>) {}
    pub(crate) const fn remove(_: Option<usize>) {}
}

/// The width of the terminal stderr (else stdout) is on, if either is one: Unix `TIOCGWINSZ`.
#[cfg(unix)]
pub(crate) fn terminal_width() -> Option<usize> {
    use std::ffi::{c_int, c_ulong};
    #[repr(C)]
    #[derive(Default)]
    struct Winsize {
        rows: u16,
        cols: u16,
        x: u16,
        y: u16,
    }
    #[cfg(all(any(target_os = "linux", target_os = "android"), not(any(target_arch = "powerpc", target_arch = "powerpc64", target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))))]
    const TIOCGWINSZ: c_ulong = 0x5413;
    #[cfg(any(not(any(target_os = "linux", target_os = "android")), target_arch = "powerpc", target_arch = "powerpc64", target_arch = "mips", target_arch = "mips32r6", target_arch = "mips64", target_arch = "mips64r6", target_arch = "sparc", target_arch = "sparc64"))]
    const TIOCGWINSZ: c_ulong = 0x4008_7468;
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }
    [2, 1].into_iter().find_map(|fd| {
        let mut size = Winsize::default();
        // SAFETY: TIOCGWINSZ writes one `winsize` to the pointer given.
        #[allow(unsafe_code)]
        let done = unsafe { ioctl(fd, TIOCGWINSZ, &raw mut size) };
        (done == 0 && size.cols > 0).then_some(usize::from(size.cols))
    })
}

/// The width of the console stderr is on: Windows' screen buffer window.
#[cfg(windows)]
pub(crate) fn terminal_width() -> Option<usize> {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        size: [i16; 2],
        cursor: [i16; 2],
        attributes: u16,
        window: [i16; 4],
        max: [i16; 2],
    }
    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(console: *mut c_void, info: *mut Info) -> i32;
    }
    const STD_ERROR_HANDLE: u32 = (-12i32).cast_unsigned();
    let mut info = Info::default();
    // SAFETY: asks for the process's own standard error handle.
    #[allow(unsafe_code)]
    let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    // SAFETY: the call writes one `Info` (an invalid handle makes it fail).
    #[allow(unsafe_code)]
    let done = unsafe { GetConsoleScreenBufferInfo(handle, &raw mut info) };
    let cols = i32::from(info.window[2]) - i32::from(info.window[0]) + 1;
    (done != 0 && cols > 0).then(|| usize::try_from(cols).unwrap_or(80))
}

/// Elsewhere: unknown.
#[cfg(not(any(unix, windows)))]
pub(crate) const fn terminal_width() -> Option<usize> {
    None
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    #![allow(clippy::unwrap_used)]

    /// The pages advised lie inside the part on 4, 16 and 64 KiB-page systems, after the
    /// kernel rounds the length up to whole pages (release review RB-4: with 4 KiB assumed, a
    /// part starting on a 64 KiB page lost up to 60 KiB past its end).
    #[test]
    fn advised_pages_stay_inside_the_part() {
        for page in [4 << 10, 16 << 10, 64 << 10] {
            for start in [0x10_0000, 0x10_1000, 0x10_4000, 0x10_ffff] {
                for len in [0, 1, 20 << 10, 64 << 10, 100 << 10, 1 << 20] {
                    let (from, to) = super::malloc::inside(start, len, page);
                    if to > from {
                        let rounded = from + (to - from).next_multiple_of(page);
                        assert!(start <= from && rounded <= start + len, "page {page} start {start:#x} len {len}");
                    }
                }
            }
        }
    }

    /// Memory that is not a mapped delta file keeps its bytes: an anonymous page given back
    /// would read as zeros behind the decoder's `&[u8]`.
    #[test]
    fn release_leaves_memory_read_in() {
        let data = vec![0xaa_u8; 1 << 20];
        super::malloc::release(&data);
        assert!(data.iter().all(|&b| b == 0xaa));
    }

    /// A mapped delta file's pages are given back and read back unchanged (the test binary as
    /// the file).
    #[test]
    #[cfg_attr(miri, ignore = "maps a file and catches SIGBUS, which Miri cannot")]
    fn release_keeps_a_mapped_file_as_it_is() {
        let path = std::env::current_exe().unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let expected = std::fs::read(&path).unwrap();
        let mut mapped = super::Mapped::from_file(&file, expected.len() as u64).unwrap();
        let delta = mapped.bytes();
        let _release = super::malloc::MappedDelta::new(delta);
        super::malloc::release(&delta[4096..]);
        assert!(delta.iter().eq(expected.iter()), "the mapped file changed");
    }
}
