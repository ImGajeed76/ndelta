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
        #[cfg(feature = "knobs")]
        if std::env::var_os("NDT_RELEASE").is_some_and(|v| v == "0") {
            return;
        }
        let Some(page) = page() else { return };
        let (start, end) = (part.as_ptr() as usize, part.as_ptr() as usize + part.len());
        let (from, to) = inside(start, part.len(), page);
        if to < from + (16 << 10) {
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
        #[cfg(feature = "knobs")]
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

/// Windows' file mapping calls (kernel32), for [`Mapped`].
#[cfg(windows)]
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

    /// The views of input files now mapped, as start and length (0: free), for the handler to
    /// tell a failed input page from any other fault: chunks of slots (one file, or every
    /// version of a history), more added as needed and never freed, which the handler walks
    /// without allocating or locking.
    struct Views {
        slots: [(std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicUsize); 16],
        next: std::sync::atomic::AtomicPtr<Views>,
    }

    impl Views {
        const fn new() -> Self {
            Self {
                slots: [const { (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0)) }; 16],
                next: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            }
        }
    }

    static VIEWS: Views = Views::new();

    /// The chunks of views, first to last.
    fn views() -> impl Iterator<Item = &'static Views> {
        let mut at: *const Views = &raw const VIEWS;
        std::iter::from_fn(move || {
            // SAFETY: `at` is null or a chunk that lives forever (`VIEWS`, or leaked).
            #[allow(unsafe_code)]
            let chunk = unsafe { at.as_ref() }?;
            at = chunk.next.load(std::sync::atomic::Ordering::Acquire);
            Some(chunk)
        })
    }

    /// Records a mapped view (a chunk is added where every slot is taken).
    pub(crate) fn add_view(start: usize, len: usize) {
        use std::sync::atomic::Ordering;
        loop {
            for (s, l) in views().flat_map(|v| v.slots.iter()) {
                if s.compare_exchange(0, start, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                    l.store(len, Ordering::Release);
                    return;
                }
            }
            let fresh: &'static mut Views = Box::leak(Box::new(Views::new()));
            let mut tail = views().last().unwrap_or(&VIEWS);
            while let Err(next) = tail.next.compare_exchange(std::ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
                #[allow(unsafe_code)]
                // SAFETY: another thread linked a chunk in: it lives forever.
                let next = unsafe { &*next };
                tail = next;
            }
        }
    }

    /// Forgets a view recorded by [`add_view`].
    pub(crate) fn remove_view(start: usize) {
        use std::sync::atomic::Ordering;
        for (s, l) in views().flat_map(|v| v.slots.iter()) {
            if s.load(Ordering::Acquire) == start {
                l.store(0, Ordering::Release);
                s.store(0, Ordering::Release);
            }
        }
    }

    fn in_view(address: usize) -> bool {
        use std::sync::atomic::Ordering;
        views().flat_map(|v| v.slots.iter()).any(|(s, l)| {
            let start = s.load(Ordering::Acquire);
            start != 0 && address.wrapping_sub(start) < l.load(Ordering::Acquire)
        })
    }
    /// `STD_ERROR_HANDLE` (-12).
    const STD_ERROR: u32 = (-12i32).cast_unsigned();

    /// Windows refuses to shorten a file while a view of it is mapped (`SetEndOfFile` fails),
    /// so a mapped input cannot shrink as on Unix; reading one of its pages can still fail
    /// (a network share gone, a removed drive), which raises `EXCEPTION_IN_PAGE_ERROR`: the
    /// process would end with no message. Where the faulting address is in a mapped input,
    /// this reports it and exits with status 1, as a failed read would; other exceptions go on
    /// to the usual handling.
    extern "system" fn on_in_page_error(pointers: *const Pointers) -> i32 {
        const MESSAGE: &[u8] = b"ndelta: an input file could not be read (it changed, or its device or share failed)\n";
        // SAFETY: Windows passes valid exception pointers to a vectored handler.
        #[allow(unsafe_code)]
        let record = unsafe { (*pointers).record };
        // SAFETY: as above, the record they point to, valid during the call.
        #[allow(unsafe_code)]
        let record = unsafe { &*record };
        let (code, parameters, address) = (record.code, record.parameters, record.information[1]);
        if !matches!(code, IN_PAGE_ERROR | ACCESS_VIOLATION) || parameters < 2 || !in_view(address) {
            return 0; // EXCEPTION_CONTINUE_SEARCH
        }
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
/// (`mmap`) and Windows (`MapViewOfFile` with `FILE_MAP_COPY`).
#[cfg(any(all(unix, target_pointer_width = "64"), windows))]
pub(crate) struct Mapped {
    data: *mut u8,
    len: usize,
    /// The file mapping object behind the view.
    #[cfg(windows)]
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

#[cfg(any(all(unix, target_pointer_width = "64"), windows))]
#[allow(unsafe_code)]
impl Mapped {
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: `data` maps `len` bytes (or is dangling for 0), readable and writable, for
        // as long as `self` lives.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.len) }
    }
}

#[cfg(windows)]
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
        // SAFETY: maps the whole file through the mapping object just made.
        let data = unsafe { win::MapViewOfFile(mapping, win::FILE_MAP_COPY, 0, 0, 0) };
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

#[cfg(windows)]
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
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    Mapped(Mapped),
}

impl Input {
    /// How it was taken in (for `-vv`).
    pub(crate) const fn how(&self) -> &'static str {
        match self {
            Self::Read(_) => "read",
            #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
            Self::Mapped(_) => "mapped",
        }
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        match self {
            Self::Read(data) => data,
            #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
            Self::Mapped(mapped) => mapped.bytes(),
        }
    }
}

/// Whether this target maps files of `MAP_MIN` bytes or more instead of reading them whole.
pub(crate) const CAN_MAP: bool = cfg!(any(all(unix, target_pointer_width = "64"), windows));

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
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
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
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    if let Some(len) = len.filter(|&len| len >= MAP_MIN) {
        return Mapped::from_file(file, len).map(Input::Mapped);
    }
    read_from(file, len).map(Input::Read)
}

/// The contents of `file` (`len` bytes if known), read to its end.
pub(crate) fn read_from(mut file: &fs::File, len: Option<u64>) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::with_capacity(len.and_then(|len| usize::try_from(len).ok()).unwrap_or(0));
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// The temporary outputs now being written, removed when the process is ended by a signal
/// (SIGINT, SIGTERM, SIGHUP; SIGBUS from a shrinking input) so that none is left beside the
/// target. Each is held as a C string in a fixed slot, which the handler reads without
/// allocating or locking (`unlink` is async-signal-safe). The handlers are installed when the
/// first temporary file is, so runs that write no file pay nothing.
#[cfg(unix)]
pub(crate) mod temps {
    use std::cell::UnsafeCell;
    use std::ffi::{c_char, c_int};
    use std::path::Path;
    use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

    /// Slots a chunk holds (outputs written at once: one, or one per `--list` worker; more
    /// chunks are added as needed, never freed), and a slot's length (`PATH_MAX`).
    const SLOTS: usize = 16;
    const LEN: usize = 4096;
    const FREE: u8 = 0;
    const WRITING: u8 = 1;
    const LIVE: u8 = 2;
    const UNLINKING: u8 = 3;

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

    /// Records `path` (absolute or relative to the working directory, which the tool never
    /// changes) and installs the signal handlers: its slot, if the path fits.
    pub(crate) fn add(path: &Path) -> Option<usize> {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if bytes.len() >= LEN || bytes.contains(&0) {
            return None;
        }
        install();
        let (chunk, k, slot) = claim();
        // SAFETY: this thread claimed the slot (WRITING): no other thread writes it, and the
        // handler reads it only after taking it from LIVE to UNLINKING.
        #[allow(unsafe_code)]
        let buf = unsafe { &mut *chunk.paths[k].get() };
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()] = 0;
        chunk.state[k].store(LIVE, Ordering::Release);
        Some(slot)
    }

    /// Forgets the path in `slot` (its file was renamed into place or removed). Only a `LIVE`
    /// slot is returned to `FREE`: if `remove_all` already moved it to `UNLINKING`, it stays
    /// claimed so no concurrent `add` can overwrite its bytes while `unlink` reads them.
    pub(crate) fn remove(slot: Option<usize>) {
        if let Some(n) = slot
            && let Some(chunk) = chunks().nth(n / SLOTS)
        {
            let _ = chunk.state[n % SLOTS].compare_exchange(LIVE, FREE, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Removes every recorded file (from a signal handler: no allocation, no locks).
    pub(crate) fn remove_all() {
        for chunk in chunks() {
            for (k, state) in chunk.state.iter().enumerate() {
                if state.compare_exchange(LIVE, UNLINKING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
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

    /// More outputs at once than a chunk holds (a `--list` run on many cores) all get a slot,
    /// each its own, and are forgotten again.
    #[cfg(test)]
    #[test]
    fn slots_grow_past_a_chunk() {
        let paths: Vec<std::path::PathBuf> = (0..3 * SLOTS + 5).map(|k| format!("ndelta-no-such-temp-{k}").into()).collect();
        let slots: Vec<usize> = paths.iter().map(|p| add(p).expect("a slot")).collect();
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
    /// concurrent `add` can overwrite its path while `unlink` reads it (release review RB-5).
    #[cfg(test)]
    #[test]
    fn remove_does_not_free_an_unlinking_slot() {
        let slot = add(Path::new("ndelta-no-such-unlinking-temp")).expect("a slot");
        let chunk = chunks().nth(slot / SLOTS).expect("chunk");
        let state = &chunk.state[slot % SLOTS];
        assert_eq!(state.compare_exchange(LIVE, UNLINKING, Ordering::AcqRel, Ordering::Acquire), Ok(LIVE));
        remove(Some(slot));
        assert_eq!(state.load(Ordering::Acquire), UNLINKING);
        // Release the test slot so parallel unit tests can reuse it.
        state.store(FREE, Ordering::Release);
    }

    fn install() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            for sig in [SIGHUP, SIGINT, SIGTERM] {
                // SAFETY: `on_signal` has the signature a signal handler needs.
                #[allow(unsafe_code)]
                let previous = unsafe { signal(sig, on_signal as extern "C" fn(c_int) as usize) };
                if previous == SIG_IGN {
                    // SAFETY: puts back an inherited `SIG_IGN` (such as under `nohup`).
                    #[allow(unsafe_code)]
                    unsafe {
                        signal(sig, SIG_IGN);
                    }
                }
            }
        });
    }
}

/// Windows: the temporary outputs now being written, removed by a console control handler
/// (Ctrl+C, Ctrl+Break, the console closed), which Windows runs on a thread of its own.
#[cfg(windows)]
pub(crate) mod temps {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static LIVE: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(Vec::new());
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    /// Records `path`: always an id here (the same signature as on Unix, where slots may run out).
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn add(path: &Path) -> Option<usize> {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((id, path.to_path_buf()));
        ONCE.call_once(|| {
            // SAFETY: registers a handler with the signature Windows calls.
            #[allow(unsafe_code)]
            unsafe {
                SetConsoleCtrlHandler(Some(on_ctrl), 1);
            }
        });
        Some(id)
    }

    pub(crate) fn remove(id: Option<usize>) {
        if let Some(id) = id {
            LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|(k, _)| *k != id);
        }
    }

    pub(crate) fn remove_all() {
        for (_, path) in LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Removes the temporary files and ends the process (status 130, as for Ctrl+C on Unix).
    extern "system" fn on_ctrl(_: u32) -> i32 {
        remove_all();
        std::process::exit(130)
    }
}

/// Elsewhere (WebAssembly): no signals to catch.
#[cfg(not(any(unix, windows)))]
pub(crate) mod temps {
    pub(crate) const fn add(_: &std::path::Path) -> Option<usize> {
        None
    }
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
