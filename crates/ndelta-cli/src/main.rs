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
  ndelta encode [-0|-1|-2|-3|-5|-6] [OPTIONS] BASE NEW [-o DELTA]
                                               write a delta that turns BASE into NEW
  ndelta decode [--threads N] BASE DELTA [-o NEW]
                                               rebuild NEW from BASE and DELTA
  ndelta info BASE DELTA                       show the size DELTA rebuilds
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
  -q                no summary line on stderr
Decoding options:
  --threads N       use up to N threads (default: one per 8 segments of the delta, at most
                    every core: less CPU time; every core decodes large deltas soonest)";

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
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};

    const M_TOP_PAD: c_int = -2;
    const M_MMAP_THRESHOLD: c_int = -3;
    const MMAP_THRESHOLD: c_int = 32 << 20;
    const TOP_PAD: c_int = 4 << 20;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn mallopt(param: c_int, value: c_int) -> c_int;
        fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
    }

    /// Whether blocks are populated as they are allocated ([`Populating`]).
    static POPULATE: AtomicBool = AtomicBool::new(false);
    /// Blocks from this size are populated.
    const POPULATE_MIN: usize = 64 << 10;
    const MADV_POPULATE_WRITE: c_int = 23;

    /// Decodes of inputs below `POPULATE_MAX` bytes in total have their large blocks (the
    /// output above all) given all their pages at once, in one `madvise`, instead of one page
    /// fault per page as they are written: level 2 decodes with a 64 KiB-1 MiB base 2.6-3.8%
    /// faster (2026-10-29). Not for large decodes: there the threads fault their parts of the
    /// output in parallel, and one thread populating it all was up to 7% slower (level 1, 15-41
    /// MB). Kernels before 5.14 refuse the advice; the pages then fault in as before.
    pub(crate) fn populate_small(total: u64) {
        if total < POPULATE_MAX {
            POPULATE.store(true, Ordering::Relaxed);
        }
    }
    const POPULATE_MAX: u64 = 4 << 20;

    /// The system allocator, populating new blocks of `POPULATE_MIN` bytes or more while
    /// [`POPULATE`] is set.
    pub(crate) struct Populating;

    #[allow(unsafe_code)]
    fn populate(block: *mut u8, len: usize) {
        if len < POPULATE_MIN || block.is_null() || !POPULATE.load(Ordering::Relaxed) {
            return;
        }
        let start = (block as usize).next_multiple_of(4096);
        let end = (block as usize + len) & !4095;
        if end > start {
            // SAFETY: the advice covers whole pages inside a block just allocated; it only
            // backs them with memory (zeroed or holding what was there), as writing would.
            unsafe {
                madvise(start as *mut c_void, end - start, MADV_POPULATE_WRITE);
            }
        }
    }

    // SAFETY: every call goes to the system allocator unchanged; `populate` only advises.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Populating {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: as the caller's.
            let block = unsafe { System.alloc(layout) };
            populate(block, layout.size());
            block
        }

        unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
            // SAFETY: as the caller's.
            unsafe { System.dealloc(block, layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            // SAFETY: as the caller's (zeroed blocks may come fresh from the kernel: left as is).
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: as the caller's.
            let moved = unsafe { System.realloc(block, layout, new_size) };
            if !moved.is_null() && new_size > layout.size() {
                // SAFETY: the grown part lies inside the new block.
                populate(unsafe { moved.add(layout.size()) }, new_size - layout.size());
            }
            moved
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

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[global_allocator]
static ALLOCATOR: malloc::Populating = malloc::Populating;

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
    fn open(path: &str) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        let file = fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let len = usize::try_from(file.metadata().map_err(|e| format!("{path}: {e}"))?.len())
            .map_err(|_| format!("{path}: too large"))?;
        if len == 0 {
            return Ok(Self { data: std::ptr::NonNull::dangling().as_ptr(), len });
        }
        // SAFETY: a private mapping of an open file; writes stay in this process. The file
        // changing meanwhile is outside what the tool promises, as for any reader.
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
    fn open(path: &str) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        let file = fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let len = usize::try_from(file.metadata().map_err(|e| format!("{path}: {e}"))?.len())
            .map_err(|_| format!("{path}: too large"))?;
        if len == 0 {
            return Ok(Self { data: std::ptr::NonNull::dangling().as_ptr(), len, mapping: std::ptr::null_mut() });
        }
        // SAFETY: a copy-on-write view of an open file (the mapping keeps it open); writes stay
        // in this process. The file changing meanwhile is outside what the tool promises.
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
        Ok(Self { data: data.cast(), len, mapping })
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl Drop for Mapped {
    fn drop(&mut self) {
        if self.len > 0 {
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

fn input(path: &str) -> Result<Input, String> {
    #[cfg(any(all(unix, target_pointer_width = "64"), windows))]
    if fs::metadata(path).is_ok_and(|m| m.len() >= MAP_MIN) {
        return Mapped::open(path).map(Input::Mapped);
    }
    read(path).map(Input::Read)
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
    level: Option<u8>,
    stream: bool,
    threads: usize,
    containers: bool,
    xz: bool,
    zstd: bool,
    zstd_high: bool,
    jvm: bool,
    corrections: bool,
    cm: bool,
    fonts: bool,
    base64: bool,
    quiet: bool,
}

/// Splits arguments into positional ones, an optional `-o` path and the options.
fn parse(args: &[String]) -> Result<Parsed<'_>, String> {
    let mut positional = Vec::new();
    let mut out = None;
    let mut level = None;
    let mut stream = false;
    let mut threads = 0;
    let mut containers = true;
    let (mut xz, mut zstd, mut jvm, mut corrections, mut cm, mut fonts, mut base64) = (true, true, true, true, true, true, true);
    let mut quiet = false;
    let mut zstd_high = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--stream" {
            stream = true;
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
    Ok(Parsed { positional, out, level, stream, threads, containers, xz, zstd, zstd_high, jvm, corrections, cm, fonts, base64, quiet })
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
    let Parsed { positional, out, level, stream, threads, containers, xz, zstd, zstd_high, jvm, corrections, cm, fonts, base64, quiet } = parse(rest)?;
    match (command.as_str(), positional.as_slice()) {
        ("encode", [base, new]) => {
            let mut base_file = input(base)?;
            let base = bytes(&mut base_file);
            let file = fs::File::open(new).map_err(|e| format!("{new}: {e}"))?;
            let new_len = file.metadata().map_err(|e| format!("{new}: {e}"))?.len();
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            malloc::tune(base.len() as u64 + new_len);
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
            let options = if zstd_high { options.zstd_high(true) } else { options };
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
                drop(file);
                let mut new_file = input(new)?;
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
            ndelta::set_decode_threads(threads);
            let mut base = input(base)?;
            let file = fs::File::open(delta).map_err(|e| format!("{delta}: {e}"))?;
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                let total = bytes(&mut base).len() as u64 + file.metadata().map_or(0, |m| m.len());
                malloc::tune(total);
                malloc::populate_small(total);
            }
            ndelta::decode_stream_mut(bytes(&mut base), io::BufReader::new(file), output(out)?)
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        ("info", [base, delta]) => {
            let base_len = fs::metadata(base)
                .map_err(|e| format!("{base}: {e}"))?
                .len();
            let delta = read(delta)?;
            let base_len = usize::try_from(base_len).map_err(|e| e.to_string())?;
            let len = ndelta::decoded_len(base_len, &delta).map_err(|e| e.to_string())?;
            println!("delta {} bytes, rebuilds {len} bytes", delta.len());
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    }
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
