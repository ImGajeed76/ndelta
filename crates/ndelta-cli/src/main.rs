//! Command-line front end: `ndelta encode|decode|info`.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss
)]

use std::fs;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
usage:
  ndelta encode [-0|-1|-2|-3|-4|-5|-6] [OPTIONS] BASE NEW [-o DELTA]
                                               write a delta that turns BASE into NEW
  ndelta decode [--threads N] [--max-output SIZE] BASE DELTA [-o NEW]
                                               rebuild NEW from BASE and DELTA
  ndelta decode [--threads N] [--max-output SIZE] --list FILE
                                               decode every line BASE<TAB>DELTA<TAB>OUT of FILE
                    (- for stdin) in one process: N workers (default one per core), each item
                    tried; failures reported as LINE: PATH: ERROR, their outputs not written,
                    and the exit status is non-zero if any item failed
  ndelta info BASE DELTA                       show the size DELTA rebuilds, its layers and what
                    a decoder needs for it (cargo features, earlier versions)
  ndelta encode [OPTIONS] EARLIER... NEW, ndelta decode [OPTIONS] EARLIER... DELTA
                                               the same after a history: EARLIER are the
                    versions before, oldest first, each a file or -d DELTA (the delta that
                    rebuilds it from those before). The delta may copy from any of the last
                    16 (the other parent of a merge: list it before the parent merged into);
                    decoding needs the history to end with the same versions, rebuilds only
                    those it needs and says how many it needs if some are missing
  ndelta --help | --version
Without -o, output goes to stdout. Levels: -0 fastest decoding (raw), -1 fastest compressed,
-2 as -3 with text coded for fast decoding, -3 default, -4 between -3 and -5 (faster to encode than
-5, faster to decode on fonts and images), -5 small, -6 smallest (slower to decode; also expands
zstd frames of the tool's high levels, see --zstd-high).
Encoding options:
  --stream          read NEW window by window (bounded memory for huge files), without the
                    archive and executable layers
  --threads N       use N threads (default: every core); large inputs are split into segments
                    by thread count, so the delta can differ with N
  --no-containers   code gzip, zip, PNG, PDF, xz and zstd contents as they are, not expanded
  --no-xz           code xz streams as they are (for decoders built without xz)
  --no-zstd         code zstd frames as they are (for decoders built without zstd)
  --zstd-high       also expand zstd frames of the tool's levels 16-21 (.pkg.tar.zst) below -6:
                    about a third of the size, decoded at 1-6 MB/s
  --no-jvm          leave DEX and class files unrenumbered (for decoders built without jvm)
  --no-corrections  expand only deflate streams zlib wrote (for decoders built without corrections)
  --no-cm           level 6 without context mixing (for decoders built without cm)
  --no-fonts        leave TrueType outlines as they are (for decoders built without fonts)
  --no-base64       code base64 text as it is, not decoded
  --no-words        at -5 and -6, code text as it is, not with the base's own vocabulary
                    (for decoders built without words)
  -q                no summary line on stderr
Decoding options:
  --threads N       use up to N threads (default: one per few milliseconds of decoding work,
                    at most every core: less CPU time; every core decodes large deltas soonest)
  --max-output SIZE refuse deltas that rebuild more than SIZE bytes (suffix K, M or G for
                    KiB, MiB, GiB), before decoding them: for deltas from untrusted sources";

fn read(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("{path}: {e}"))
}

/// Where base files are mapped: 64-bit Unix, where `mmap` takes the same arguments
/// everywhere (`off_t` is 64 bits; the protection and flag values below are common to Linux,
/// macOS and the BSDs). Elsewhere they are read.
#[cfg(all(unix, target_pointer_width = "64"))]
mod sys {
    use std::ffi::{c_int, c_void};

    pub(crate) const PROT_READ: c_int = 1;
    pub(crate) const PROT_WRITE: c_int = 2;
    pub(crate) const MAP_PRIVATE: c_int = 2;
    /// Linux charges a private writable mapping its whole length against the memory it will
    /// commit unless told not to: a 20 GB base was refused on an 11 GB machine (ENOMEM). Only
    /// pages a filter rewrites need memory. Elsewhere 0 (macOS ignores the flag).
    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
    const SIGBUS: c_int = 7;
    #[cfg(not(target_os = "linux"))]
    const SIGBUS: c_int = 10;

    /// A mapped input that shrinks while it is read (another program truncating or rewriting
    /// it) raises SIGBUS on the first page past its new end: the process would die with no
    /// message. This reports it and exits with status 1, as a failed read would. Only
    /// async-signal-safe calls (`write`, `_exit`).
    extern "C" fn on_sigbus(_: c_int) {
        const MESSAGE: &[u8] = b"ndelta: an input file changed size while it was read\n";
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
mod malloc {
    use std::ffi::{c_int, c_void};
    use std::mem::MaybeUninit;

    const M_TOP_PAD: c_int = -2;
    const M_MMAP_THRESHOLD: c_int = -3;
    const MMAP_THRESHOLD: c_int = 32 << 20;
    const TOP_PAD: c_int = 4 << 20;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn mallopt(param: c_int, value: c_int) -> c_int;
        fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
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

    /// Gives back the whole pages of `part`, a stretch of this decode's delta (read into memory
    /// once, decoded once) the decoder has read for the last time: the literal blocks of a
    /// one-stream delta were held with the whole output to the end (compressed data: as much
    /// again as the output). Stretches under 16 KiB are left (a system call each; the decoder
    /// gives back one literal block, at most 128 KiB, at a time).
    #[allow(unsafe_code)]
    fn release(part: &[u8]) {
        // Research (`NDT_RELEASE=0`): nothing given back.
        #[cfg(feature = "knobs")]
        if std::env::var_os("NDT_RELEASE").is_some_and(|v| v == "0") {
            return;
        }
        let from = (part.as_ptr() as usize).next_multiple_of(4096);
        let to = (part.as_ptr() as usize + part.len()) & !4095;
        if to >= from + (16 << 10) {
            // SAFETY: whole pages inside `part`, memory this process owns that is not read again
            // (`ndelta::set_input_release`); they read as zeros if it were.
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
        let start = room.as_mut_ptr() as usize;
        let end = start + room.len();
        let (full_from, full_to) = (start.next_multiple_of(HUGE), end & !(HUGE - 1));
        let advise = |from: usize, to: usize| {
            let (from, to) = (from & !4095, to.next_multiple_of(4096));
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
        let start = (room.as_mut_ptr() as usize).next_multiple_of(4096);
        let end = (room.as_mut_ptr() as usize + room.len()) & !4095;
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
const MALLOC_TUNE_MIN: u64 = 256 << 10;

/// Windows' file mapping calls (kernel32), for [`Mapped`].
#[cfg(windows)]
mod win {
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
    /// tell a failed input page from any other fault; the tool maps at most a few at once.
    static VIEWS: [(std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicUsize); 4] =
        [const { (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0)) }; 4];

    /// Records a mapped view (unrecorded if every slot is taken: its faults then go unreported).
    pub(crate) fn add_view(start: usize, len: usize) {
        use std::sync::atomic::Ordering;
        for (s, l) in &VIEWS {
            if s.compare_exchange(0, start, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                l.store(len, Ordering::Release);
                return;
            }
        }
    }

    /// Forgets a view recorded by [`add_view`].
    pub(crate) fn remove_view(start: usize) {
        use std::sync::atomic::Ordering;
        for (s, l) in &VIEWS {
            if s.load(Ordering::Acquire) == start {
                l.store(0, Ordering::Release);
                s.store(0, Ordering::Release);
            }
        }
    }

    fn in_view(address: usize) -> bool {
        use std::sync::atomic::Ordering;
        VIEWS.iter().any(|(s, l)| {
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
struct Mapped {
    data: *mut u8,
    len: usize,
    /// The file mapping object behind the view.
    #[cfg(windows)]
    mapping: win::Handle,
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
impl Mapped {
    /// Maps `file`, `len` bytes long, opened from `path`.
    fn from_file(file: &fs::File, len: u64, path: &str) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        let len = usize::try_from(len).map_err(|_| format!("{path}: too large"))?;
        if len == 0 {
            return Ok(Self { data: std::ptr::NonNull::dangling().as_ptr(), len });
        }
        sys::catch_sigbus();
        // SAFETY: a private mapping of an open file; writes stay in this process. The file
        // shrinking meanwhile raises SIGBUS, which `catch_sigbus` turns into an error exit.
        let data = unsafe {
            sys::mmap(
                std::ptr::null_mut(),
                len,
                sys::PROT_READ | sys::PROT_WRITE,
                sys::MAP_PRIVATE | sys::MAP_NORESERVE,
                file.as_raw_fd(),
                0,
            )
        };
        if data == sys::FAILED {
            return Err(format!("{path}: {}", io::Error::last_os_error()));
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
    /// Maps `file`, `len` bytes long, opened from `path`.
    fn from_file(file: &fs::File, len: u64, path: &str) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        let len = usize::try_from(len).map_err(|_| format!("{path}: too large"))?;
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
            return Err(format!("{path}: {}", io::Error::last_os_error()));
        }
        // SAFETY: maps the whole file through the mapping object just made.
        let data = unsafe { win::MapViewOfFile(mapping, win::FILE_MAP_COPY, 0, 0, 0) };
        if data.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: closes the mapping object made above, which nothing else uses.
            unsafe {
                win::CloseHandle(mapping);
            }
            return Err(format!("{path}: {error}"));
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
                sys::munmap(self.data.cast(), self.len);
            }
        }
    }
}

/// An input file: mapped from `MAP_MIN` bytes on (where possible), else read.
enum Input {
    Read(Vec<u8>),
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    Mapped(Mapped),
}

/// Files below this size are read: mapping them cost more than copying (documents of 20–70
/// KB decoded 3% slower, 2026-10). Re-measured 2026-10-29 at level 2 (36 pairs, fonts, images,
/// documents, source): from 64 KiB mapping pays (base 64–256 KiB decode 4% faster, 256 KiB–1
/// MiB 14%: the copy's page faults; encode 0.4–1.5% faster), below it neither way.
#[cfg(any(all(unix, target_pointer_width = "64"), windows))]
const MAP_MIN: u64 = 64 << 10;

/// Decodes the delta `file` (opened from `path`) against `base` into `sink`. A delta file of
/// `MAP_MIN` bytes or more is mapped: decoded where it is, not read into memory, and its parts
/// given back once read (`malloc::release`).
fn decode_file(base: &mut [u8], file: fs::File, path: &str, sink: Box<dyn Write>, options: ndelta::DecodeOptions) -> Result<(), String> {
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    {
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
        if len >= MAP_MIN {
            let mut mapped = Mapped::from_file(&file, len, path)?;
            return ndelta::decode_mapped_mut(base, mapped.bytes(), sink, options)
                .map(|_| ())
                .map_err(|e| e.to_string());
        }
    }
    #[cfg(not(any(all(unix, target_pointer_width = "64"), windows)))]
    let _ = path;
    ndelta::decode_stream_mut(base, io::BufReader::new(file), sink, options)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `path` opened, and its length from the open file (one path lookup: a separate stat walked
/// the path again, a twentieth of a fresh 21-record history read's cycles).
fn open_input(path: &str) -> Result<(fs::File, u64), String> {
    let file = fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len();
    Ok((file, len))
}

fn input(path: &str) -> Result<Input, String> {
    let (file, len) = open_input(path)?;
    input_from(&file, len, path)
}

/// The input `file` (`len` bytes, opened from `path`), mapped or read.
fn input_from(file: &fs::File, len: u64, path: &str) -> Result<Input, String> {
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    if len >= MAP_MIN {
        return Mapped::from_file(file, len, path).map(Input::Mapped);
    }
    read_from(file, len, path).map(Input::Read)
}

/// The contents of `file` (`len` bytes, opened from `path`).
fn read_from(mut file: &fs::File, len: u64, path: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut data = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.read_to_end(&mut data).map_err(|e| format!("{path}: {e}"))?;
    Ok(data)
}

fn bytes(input: &mut Input) -> &mut [u8] {
    match input {
        Input::Read(data) => data,
        #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
        Input::Mapped(mapped) => mapped.bytes(),
    }
}

/// The output file, or stdout.
fn output(path: Option<&str>) -> Result<Box<dyn Write>, String> {
    Ok(match path {
        Some(p) => Box::new(io::BufWriter::new(
            fs::File::create(p).map_err(|e| format!("{p}: {e}"))?,
        )),
        None => Box::new(io::BufWriter::new(io::stdout().lock())),
    })
}

/// Parsed command line: positional arguments, the `-o` path and the options.
#[allow(clippy::struct_excessive_bools)] // independent switches
struct Parsed<'a> {
    positional: Vec<&'a str>,
    out: Option<&'a str>,
    stream: bool,
    threads: usize,
    max_output: usize,
    /// The encoder's settings: level, threads and layer switches.
    options: ndelta::Options,
    quiet: bool,
    /// Which positionals are deltas (`-d`): versions of a history given as deltas.
    deltas: Vec<usize>,
    /// `--list`: the file (or `-`) of items to decode.
    list: Option<&'a str>,
}

/// A byte count, with an optional K, M or G suffix (powers of 1024).
fn size(s: &str) -> Option<usize> {
    let (digits, shift) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 10),
        b'M' | b'm' => (&s[..s.len() - 1], 20),
        b'G' | b'g' => (&s[..s.len() - 1], 30),
        _ => (s, 0),
    };
    digits.parse::<usize>().ok()?.checked_mul(1 << shift)
}

/// Splits arguments into positional ones, an optional `-o` path and the options.
fn parse(args: &[String]) -> Result<Parsed<'_>, String> {
    let mut positional = Vec::new();
    let mut out = None;
    let mut level = None;
    let mut stream = false;
    let mut threads = 0;
    let mut list = None;
    let mut max_output = usize::MAX;
    let mut containers = true;
    let (mut xz, mut zstd, mut jvm, mut corrections, mut cm, mut fonts, mut base64, mut words) = (true, true, true, true, true, true, true, true);
    let mut quiet = false;
    let mut zstd_high = false;
    let mut deltas = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--stream" {
            stream = true;
        } else if arg == "--max-output" {
            let n = it.next().ok_or("--max-output needs a size")?;
            max_output = size(n).ok_or_else(|| format!("--max-output: not a size: {n}"))?;
        } else if arg == "--list" {
            list = Some(it.next().ok_or("--list needs a file of items (- for stdin)")?.as_str());
        } else if arg == "--threads" {
            let n = it.next().ok_or("--threads needs a number")?;
            threads = n.parse().map_err(|_| format!("--threads: not a number: {n}"))?;
        } else if arg == "--no-containers" {
            containers = false;
        } else if arg == "--no-xz" {
            xz = false;
        } else if arg == "--no-zstd" {
            zstd = false;
        } else if arg == "--zstd-high" {
            zstd_high = true;
        } else if arg == "--no-jvm" {
            jvm = false;
        } else if arg == "--no-corrections" {
            corrections = false;
        } else if arg == "--no-cm" {
            cm = false;
        } else if arg == "--no-fonts" {
            fonts = false;
        } else if arg == "--no-base64" {
            base64 = false;
        } else if arg == "--no-words" {
            words = false;
        } else if arg == "-d" {
            deltas.push(positional.len());
            positional.push(it.next().ok_or("-d needs a delta's path")?.as_str());
        } else if arg == "-q" {
            quiet = true;
        } else if arg == "-o" {
            out = Some(it.next().ok_or("-o needs a path")?.as_str());
        } else if let Some(digit) = arg.strip_prefix('-').filter(|d| d.len() == 1) {
            let l: u8 = digit.parse().map_err(|_| format!("unknown option {arg}"))?;
            if l > 6 {
                return Err("level must be -0 to -6".to_owned());
            }
            level = Some(l);
        } else {
            positional.push(arg.as_str());
        }
    }
    let options = ndelta::Options::level(level.unwrap_or(3))
        .threads(threads)
        .containers(containers)
        .xz(xz)
        .zstd(zstd)
        .jvm(jvm)
        .corrections(corrections)
        .cm(cm)
        .fonts(fonts)
        .base64(base64);
    // Switched on by level (6, and 5-6), only ever switched off here.
    let options = if zstd_high { options.zstd_high(true) } else { options };
    let options = if words { options } else { options.words(false) };
    Ok(Parsed { positional, out, stream, threads, max_output, options, quiet, deltas, list })
}

fn run(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    match command.as_str() {
        "-h" | "--help" | "help" => {
            println!("{}", USAGE.trim_start_matches("usage:\n"));
            return Ok(());
        }
        "-V" | "--version" => {
            println!("ndelta {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let Parsed { positional, out, stream, threads, max_output, options, quiet, deltas, list } = parse(rest)?;
    if let Some(list) = list {
        let alone = command == "decode" && positional.is_empty() && deltas.is_empty() && out.is_none() && !stream;
        return decode_list(list, alone, (threads, max_output));
    }
    if positional.len() > 2 || !deltas.is_empty() {
        if stream {
            return Err("--stream takes one base, not a history".to_owned());
        }
        return after_history(command, &positional, &deltas, out, options, threads, max_output, quiet);
    }
    match (command.as_str(), positional.as_slice()) {
        ("encode", [base, new]) => {
            let mut base_file = input(base)?;
            let base = bytes(&mut base_file);
            let (file, new_len) = open_input(new)?;
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            malloc::tune(base.len() as u64 + new_len);
            let start = Instant::now();
            let size = if stream {
                ndelta::encode_stream(
                    &*base,
                    io::BufReader::new(file),
                    new_len,
                    output(out)?,
                    options,
                )
                .map_err(|e| e.to_string())?
            } else {
                let mut new_file = input_from(&file, new_len, new)?;
                let delta = ndelta::encode_with_mut(base, bytes(&mut new_file), options);
                let mut sink = output(out)?;
                sink.write_all(&delta)
                    .and_then(|()| sink.flush())
                    .map_err(|e| e.to_string())?;
                delta.len() as u64
            };
            if !quiet {
                eprintln!(
                    "{new_len} -> {size} bytes ({:.3}% of new) in {:.2?}",
                    100.0 * size as f64 / new_len.max(1) as f64,
                    start.elapsed()
                );
            }
            Ok(())
        }
        ("decode", [base, delta]) => {
            let mut base = input(base)?;
            let file = fs::File::open(delta).map_err(|e| format!("{delta}: {e}"))?;
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                let total = bytes(&mut base).len() as u64 + file.metadata().map_or(0, |m| m.len());
                malloc::tune(total);
                malloc::output_pages(total);
            }
            let options = ndelta::DecodeOptions::default().threads(threads).max_output(max_output);
            decode_file(bytes(&mut base), file, delta, output(out)?, options)?;
            #[cfg(feature = "knobs")]
            if std::env::var_os("NDT_DSTAT").is_some() {
                eprintln!("NDTWORK {}", ndelta::research_decode_work());
            }
            Ok(())
        }
        ("info", [base, delta]) => {
            let base_len = fs::metadata(base)
                .map_err(|e| format!("{base}: {e}"))?
                .len();
            let delta = read(delta)?;
            let base_len = usize::try_from(base_len).map_err(|e| e.to_string())?;
            let (layers, features, back) = ndelta::describe(base_len, &delta).map_err(|e| e.to_string())?;
            match ndelta::decoded_len(base_len, &delta) {
                Ok(len) => println!("delta {} bytes, rebuilds {len} bytes", delta.len()),
                Err(ndelta::Error::NeedsEarlier(_)) => println!("delta {} bytes", delta.len()),
                Err(e) => return Err(e.to_string()),
            }
            println!("layers: {}", layers.join(" > "));
            let features = if features.is_empty() { "none beyond the core".to_owned() } else { features.join(", ") };
            let versions = if back == 1 { "the base alone".to_owned() } else { format!("the {back} versions before it") };
            println!("decoding needs: features {features}; {versions}");
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// `encode`, `decode` or `info` after a history: every positional but the last is an earlier
/// version (a delta where `deltas` names it), oldest first.
#[allow(clippy::too_many_arguments)]
fn after_history(
    command: &str,
    positional: &[&str],
    deltas: &[usize],
    out: Option<&str>,
    options: ndelta::Options,
    threads: usize,
    max_output: usize,
    quiet: bool,
) -> Result<(), String> {
    let (last, earlier) = positional.split_last().ok_or(USAGE)?;
    if earlier.is_empty() || deltas.contains(&earlier.len()) {
        return Err(USAGE.to_owned());
    }
    // An encode after whole versions uses only the last few: older ones are not even opened
    // (a long history's encode read them all each time).
    let skipped = if command == "encode" && deltas.is_empty() {
        earlier.len().saturating_sub(ndelta::history_window(options))
    } else {
        0
    };
    let earlier = &earlier[skipped..];
    let mut files = earlier.iter().map(|path| input(path)).collect::<Result<Vec<_>, _>>()?;
    let (last_file, last_len) = open_input(last)?;
    // Rebuilt versions are allocated and freed one after another: the tuned allocator reuses
    // their memory instead of mapping and zeroing fresh pages for each (200 versions of 1 MB:
    // most of the time was page faults).
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    malloc::tune(files.iter_mut().map(|file| bytes(file).len() as u64).sum::<u64>() + last_len);
    let history: Vec<ndelta::Version> = files
        .iter_mut()
        .enumerate()
        .map(|(k, file)| {
            let data = &*bytes(file);
            if deltas.contains(&k) { ndelta::Version::Delta(data) } else { ndelta::Version::Data(data) }
        })
        .collect();
    match command {
        "encode" => {
            let new = read_from(&last_file, last_len, last)?;
            let start = Instant::now();
            let delta = ndelta::encode_with(&history[..], &new, options).map_err(|e| e.to_string())?;
            let mut sink = output(out)?;
            sink.write_all(&delta).and_then(|()| sink.flush()).map_err(|e| e.to_string())?;
            if !quiet {
                eprintln!(
                    "{} -> {} bytes ({:.3}% of new) in {:.2?}",
                    new.len(),
                    delta.len(),
                    100.0 * delta.len() as f64 / new.len().max(1) as f64,
                    start.elapsed()
                );
            }
            Ok(())
        }
        "decode" | "info" => {
            let delta = read_from(&last_file, last_len, last)?;
            let options = ndelta::DecodeOptions::default().threads(threads).max_output(max_output);
            let data = ndelta::decode_with(&history[..], &delta, options).map_err(|e| e.to_string())?;
            if command == "info" {
                println!("delta {} bytes, rebuilds {} bytes", delta.len(), data.len());
                return Ok(());
            }
            let mut sink = output(out)?;
            sink.write_all(&data).and_then(|()| sink.flush()).map_err(|e| e.to_string())
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// `decode --list`: every `BASE<TAB>DELTA<TAB>OUT` line of `list` (a file, or `-` for stdin)
/// decoded by `threads` workers (0: one per core), each reusing one decoder: a process per small
/// item paid five times its decoding in start-up, page faults and table set-up. Every item is
/// tried; each failure is reported as `LINE: PATH: ERROR`, and its output is not written.
/// `alone`: no other paths, nor options that only one item takes, were given.
fn decode_list(list: &str, alone: bool, (threads, max_output): (usize, usize)) -> Result<(), String> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    if !alone {
        return Err("--list takes every path from its file: ndelta decode [--threads N] [--max-output SIZE] --list FILE".to_owned());
    }
    let text = if list == "-" { io::read_to_string(io::stdin()) } else { fs::read_to_string(list) }
        .map_err(|e| format!("{list}: {e}"))?;
    let items: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(n, line)| (n + 1, line.strip_suffix('\r').unwrap_or(line)))
        .filter(|(_, line)| !line.is_empty())
        .collect();
    let cores = || std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let workers = if threads == 0 { cores() } else { threads }.min(items.len()).max(1);
    // Several items at once: one thread each.
    let options = ndelta::DecodeOptions::default().threads(if workers > 1 { 1 } else { threads }).max_output(max_output);
    let next = AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut decoder = ndelta::Decoder::new();
                let mut data = Vec::new();
                while let Some(&(line, item)) = items.get(next.fetch_add(1, Relaxed)) {
                    if let Err(e) = decode_item(list, item, &mut decoder, &mut data, options) {
                        failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((line, e));
                    }
                }
            });
        }
    });
    let mut failed = failed.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    failed.sort_unstable();
    for (line, e) in &failed {
        eprintln!("{line}: {e}");
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("{} of {} items failed", failed.len(), items.len())) }
}

/// One `BASE<TAB>DELTA<TAB>OUT` item of `list`, decoded with `decoder` into `data` and written:
/// the output only once decoded whole, removed if writing it fails.
fn decode_item(list: &str, item: &str, decoder: &mut ndelta::Decoder, data: &mut Vec<u8>, options: ndelta::DecodeOptions) -> Result<(), String> {
    let [base, delta, out] = item.split('\t').collect::<Vec<_>>()[..] else {
        return Err(format!("{list}: not BASE<TAB>DELTA<TAB>OUT"));
    };
    let mut base_file = input(base)?;
    let (file, len) = open_input(delta)?;
    let delta_bytes = read_from(&file, len, delta)?;
    decoder
        .decode_into(&bytes(&mut base_file)[..], &delta_bytes, options, data)
        .map_err(|e| format!("{delta}: {e}"))?;
    fs::write(out, &*data).map_err(|e| {
        let _ = fs::remove_file(out);
        format!("{out}: {e}")
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ndelta: {e}");
            ExitCode::FAILURE
        }
    }
}
