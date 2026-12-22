//! Delta compression built for text, usable for anything.
//!
//! ```
//! let base = b"fn main() {\n    println!(\"hello\");\n}\n";
//! let new = b"fn main() {\n    println!(\"hello, world\");\n}\n";
//! let delta = ndelta::encode(base, new);
//! assert_eq!(ndelta::decode(base, &delta).unwrap(), new);
//! ```
//!
//! The crate is `no_std` with `alloc` when the `std` feature (on by default) is off: it then
//! runs on one thread and has no streaming functions.

#![no_std]
// Growth the input decides goes through `grow` (C21, `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

extern crate alloc;
// Research code and tests print and keep per-thread counts with `std`'s macros.
#[cfg(any(ndelta_research, test))]
#[macro_use]
extern crate std;
#[cfg(all(not(ndelta_research), not(test), feature = "std"))]
extern crate std;
// Research builds are compiler switches, not Cargo features (`RUSTFLAGS="--cfg ndelta_knobs
// --cfg ndelta_research"`): the research code needs the knobs, and the knobs need `std`.
#[cfg(all(ndelta_research, not(ndelta_knobs)))]
compile_error!("`--cfg ndelta_research` needs `--cfg ndelta_knobs` as well");
#[cfg(all(ndelta_knobs, not(feature = "std")))]
compile_error!("`--cfg ndelta_knobs` needs the `std` feature");

/// Test builds: notes a format value a decode read, for the frozen corpus's coverage
/// ([`trace`]); nothing in other builds.
macro_rules! trace {
    ($what:expr, $value:expr) => {
        #[cfg(test)]
        crate::trace::note($what, $value);
    };
}

mod approx;
#[cfg(feature = "base64")]
mod base64;
// The layer byte is known everywhere (to name the feature a decoder lacks).
#[cfg(feature = "fonts")]
mod font;
#[cfg(not(feature = "fonts"))]
mod font {
    pub(crate) const FONT_BYTE: u8 = 0x80;
}
#[cfg(feature = "cm")]
mod cm;
#[cfg(not(feature = "cm"))]
#[path = "cm_stub.rs"]
mod cm;
mod codec;
mod callsite;
mod check;
mod layers;
mod codesign;
#[cfg(feature = "jvm")]
mod dex;
#[cfg(all(feature = "containers", feature = "jvm"))]
mod jclass;
#[cfg(not(feature = "jvm"))]
mod jvm_stub;
#[cfg(not(feature = "jvm"))]
use jvm_stub::dex;
#[cfg(all(feature = "containers", not(feature = "jvm")))]
use jvm_stub::jclass;
#[cfg(feature = "containers")]
mod container;
#[cfg(all(feature = "containers", not(feature = "corrections")))]
mod correct_stub;
mod encode;
mod fast;
mod fast2;
mod fast_approx;
mod fast_tables;
mod filter;
mod grow;
mod fse;
#[cfg(ndelta_research)]
#[doc(hidden)]
pub use approx::stats as approx_stats;
/// The container pieces rebuilt so far (`kind plain these ns`, research builds), then cleared.
#[cfg(all(ndelta_knobs, feature = "containers"))]
#[doc(hidden)]
#[must_use]
pub fn research_pieces() -> Vec<String> {
    container::research::take_pieces()
}
/// Decode work counted so far by layout (research builds, `NDT_DSTAT=1`).
#[cfg(ndelta_knobs)]
#[doc(hidden)]
#[must_use]
pub fn research_decode_work() -> String {
    tune::work::report()
}
#[cfg(ndelta_research)]
#[doc(hidden)]
pub use encode::stats;
#[cfg(feature = "std")]
pub use stream::{decode_stream, decode_stream_mut, encode_stream};
/// Not part of the public API: the command-line tool's decode of a delta file it mapped.
#[cfg(feature = "std")]
#[doc(hidden)]
pub use stream::decode_mapped_mut;
mod lit_prior;
mod model;
mod history;
pub use history::{Chain, Version};
#[cfg(ndelta_research)]
#[doc(hidden)]
pub use history::research_backs;
mod raw;
mod priors;
mod rans;
mod rc;
mod soft;
mod dict;
mod fast_words;
mod sa;
mod limits;
pub use limits::{Limit, LimitError, Limits};
#[cfg(feature = "std")]
mod stream;
mod math;
mod sync;
mod tune;
#[cfg(test)]
mod trace;
#[cfg(all(test, feature = "std"))]
mod frozen;
#[cfg(all(test, feature = "std", feature = "cm", feature = "words", feature = "jvm"))]
mod format_data;
mod phases;
#[cfg(kani)]
mod proofs;
// Also with `std` alone: the stream encoder walks zip headers (and does nothing with them
// without the `containers` feature).
#[cfg(any(feature = "containers", feature = "std"))]
mod zip;
#[cfg(all(test, feature = "std", feature = "containers"))]
mod made_bases;
#[cfg(feature = "words")]
mod words;
// The layer byte is known everywhere (to name the feature a decoder lacks).
#[cfg(not(feature = "words"))]
mod words {
    pub(crate) const WORDS_BYTE: u8 = 0xA0;
}
#[cfg(all(ndelta_research, feature = "words"))]
#[doc(hidden)]
pub use words::{research_dict as words_dict, research_encode as words_encode, research_features as words_features};
#[cfg(all(ndelta_research, feature = "containers"))]
#[doc(hidden)]
pub use container::{reset_idat_steps, take_idat_steps};

/// What `std`'s prelude has and `core`'s lacks.
#[allow(unused_imports)]
mod prelude {
    pub(crate) use alloc::borrow::ToOwned;
    pub(crate) use alloc::boxed::Box;
    pub(crate) use alloc::string::String;
    pub(crate) use alloc::vec;
    pub(crate) use alloc::vec::Vec;
}

use prelude::*;
pub(crate) use sync::{Lim, parallel, threads_available};

mod framing;
mod schedule;
mod pipeline;
mod body;
mod decoding;
// The parts above, split by topic: their items are used here and by each other as in one file.
#[allow(clippy::wildcard_imports)]
pub(crate) use self::{framing::*, schedule::*, pipeline::*, body::*, decoding::*};

use core::fmt;

/// Reasons a delta can fail to decode. More may come in later releases.
///
/// The decoder finds that a delta does not fit, not always why: a delta decoded against the
/// wrong base may read past its end ([`Error::Truncated`]) or find values out of range
/// ([`Error::Corrupt`]), and one that only splices the base can decode to wrong data, unless
/// it carries a check value of its output ([`Options::check`]), which finds the rest
/// ([`Error::Mismatch`]).
///
/// Every entry point names a refused delta with the same error, with two format allowances
/// (FORMAT.md, "Errors") and one finite-memory allowance: on 32-bit targets a count past the
/// address space is [`Error::Corrupt`] where 64-bit targets read on to [`Error::Truncated`]; a
/// delta declaring more output than can be held that is damaged as well may be [`Error::TooLarge`]
/// to [`decode`] and [`Decoder`] (which hold the whole output) and corrupt or truncated to the
/// stream decoders (which meet the damage first); and with a finite [`DecodeOptions::max_memory`],
/// entry points with different memory needs (such as copying vs in-place filtering, incremental
/// filter undo, or streaming Filter 8 page hashes) may name [`Error::TooLarge`] where another
/// entry point meets a decode fault first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The delta ended before the output was complete (or was made against a different base).
    Truncated,
    /// The delta is malformed or was made against a different base.
    Corrupt,
    /// The delta would produce more output than [`DecodeOptions::max_output`] allows, need more
    /// memory than [`DecodeOptions::max_memory`] allows, or exceed a layer's format limit.
    TooLarge,
    /// The delta starts with a version byte this library does not know: a newer format
    /// version, or not an ndelta delta at all.
    UnsupportedVersion,
    /// The delta uses a layer this build of the library leaves out: the cargo feature named
    /// (`containers`, `corrections`, `xz`, `zstd`, `jvm`, `fonts`, `base64`, `words` or `cm`).
    /// Encoders for such decoders switch the layer off: [`Options::containers`],
    /// [`Options::corrections`], [`Options::xz`], [`Options::zstd`], [`Options::jvm`],
    /// [`Options::fonts`], [`Options::base64`], [`Options::words`], [`Options::cm`].
    MissingFeature(&'static str),
    /// The delta was made after more earlier versions than were given (the count it needs):
    /// [`decode`].
    NeedsEarlier(usize),
    /// The rebuilt data does not match the delta's check value ([`Options::check`]): the delta
    /// was made against a different base, or it is damaged. Stream decoders find it at the end,
    /// after writing the data, which must then be discarded.
    Mismatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "delta is truncated (or does not match the base)",
            Self::Corrupt => "delta is corrupt or does not match the base",
            Self::TooLarge => "delta exceeds the decode's output or memory limit",
            Self::UnsupportedVersion => {
                "delta has an unknown format version (or is not an ndelta delta)"
            }
            Self::NeedsEarlier(count) => {
                return write!(f, "delta needs the {count} versions before it (as data or deltas)");
            }
            Self::MissingFeature(feature) => {
                return write!(f, "delta needs the `{feature}` feature, which this build leaves out");
            }
            Self::Mismatch => "rebuilt data does not match the delta's check (wrong base or damaged delta)",
        })
    }
}

impl core::error::Error for Error {}

/// Data of the caller's changed in place for a while (filtered, tables zeroed): `undo` puts it
/// back when the guard drops, also when a panic unwinds through it, so that what a `_mut`
/// function took is as it was after any return.
pub(crate) struct InPlace<'a, U: FnMut(&mut [u8])> {
    data: &'a mut [u8],
    undo: U,
}

impl<'a, U: FnMut(&mut [u8])> InPlace<'a, U> {
    /// `data`, already changed, and how to put it back.
    pub(crate) fn new(data: &'a mut [u8], undo: U) -> Self {
        Self { data, undo }
    }
}

impl<U: FnMut(&mut [u8])> core::ops::Deref for InPlace<'_, U> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.data
    }
}

impl<U: FnMut(&mut [u8])> core::ops::DerefMut for InPlace<'_, U> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.data
    }
}

impl<U: FnMut(&mut [u8])> Drop for InPlace<'_, U> {
    fn drop(&mut self) {
        (self.undo)(self.data);
    }
}

/// The caller's base changed in place by a filter ([`InPlace`]), with the limits of decodes
/// against it, whose base is made ([`sync::Lim::changed`]): a layer inside that scans it
/// charges what it finds, as for a copy a layer makes.
#[cfg(any(feature = "std", feature = "containers"))]
pub(crate) struct Filtered<'a, 'h, U: FnMut(&mut [u8])> {
    data: InPlace<'a, U>,
    mem: sync::Mem<'h>,
}

#[cfg(any(feature = "std", feature = "containers"))]
impl<'a, 'h, U: FnMut(&mut [u8])> Filtered<'a, 'h, U> {
    /// `data`, already filtered, how to put it back, and the limits of the layer that filtered it.
    pub(crate) fn new(data: &'a mut [u8], undo: U, lim: Lim<'h>) -> Self {
        Self { data: InPlace::new(data, undo), mem: lim.changed() }
    }

    /// Limits of at most `out` bytes of output for decodes against the filtered base.
    pub(crate) fn lim(&self, out: usize) -> Lim<'_> {
        self.mem.lim(out)
    }
}

#[cfg(any(feature = "std", feature = "containers"))]
impl<U: FnMut(&mut [u8])> core::ops::Deref for Filtered<'_, '_, U> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data
    }
}

/// Probes a lookup in an open-addressing table at most half full walks at most (C26, sweep W096,
/// W097, W140, W145): its slots are a hash of the data that anyone can work out, so crafted data
/// can make all of them one run, each lookup walking it; random hashes make a run this long about
/// e^-48 of the time. Past it a lookup stops: a table of the decoder is refused, an encoder's
/// finds nothing more there.
pub(crate) const PROBES: usize = 256;

/// Sorts `v` through the `u64` sort the crate's other sorts share: each element type a sort is
/// instantiated for costs the decoder about 3 KB.
pub(crate) fn sort_indices(v: &mut [usize]) {
    let mut keys: Vec<u64> = v.iter().map(|&k| k as u64).collect();
    keys.sort_unstable();
    for (k, key) in v.iter_mut().zip(keys) {
        *k = usize::try_from(key).unwrap_or(usize::MAX);
    }
}

/// Sorts the pairs `v` as [`sort_indices`] sorts indices (pairs of values below 2^32 as one
/// key; others, which no file below 4 GiB has, by insertion).
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn sort_ranges(v: &mut [(usize, usize)]) {
    if v.iter().all(|&(a, b)| (a as u64) >> 32 == 0 && (b as u64) >> 32 == 0) {
        let mut keys: Vec<u64> = v.iter().map(|&(a, b)| (a as u64) << 32 | b as u64).collect();
        keys.sort_unstable();
        for (r, key) in v.iter_mut().zip(keys) {
            *r = ((key >> 32) as usize, key as u32 as usize);
        }
    } else {
        for k in 1..v.len() {
            let mut j = k;
            while j > 0 && v[j - 1] > v[j] {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
    }
}

/// The indices `0..n` in the order of `key`, ties in index order (as a stable sort leaves
/// them), through the one `(u64, u32)` sort the crate's keyed sorts share: each element type
/// or closure a sort is instantiated for costs 3-8 KB of code. `n` is below 2^32 (counts of
/// streams, parts or symbols).
pub(crate) fn order_by_key(n: usize, key: impl Fn(usize) -> u64) -> Vec<usize> {
    debug_assert!(u32::try_from(n).is_ok());
    #[allow(clippy::cast_possible_truncation)]
    let mut keyed: Vec<(u64, u32)> = (0..n).map(|i| (key(i), i as u32)).collect();
    keyed.sort_unstable();
    keyed.into_iter().map(|(_, i)| i as usize).collect()
}

/// `v`'s items in the order of `order` (a permutation of its indices, [`order_by_key`]).
pub(crate) fn in_order<T>(v: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut slots: Vec<Option<T>> = v.into_iter().map(Some).collect();
    order.iter().filter_map(|&i| slots[i].take()).collect()
}

/// Sorts `v` largest first, through the `u64` sort (values: ties are alike).
pub(crate) fn sort_descending(v: &mut [usize]) {
    let mut keys: Vec<u64> = v.iter().map(|&k| !(k as u64)).collect();
    keys.sort_unstable();
    for (k, key) in v.iter_mut().zip(keys) {
        *k = usize::try_from(!key).unwrap_or(usize::MAX);
    }
}

/// Decoder settings: the most output and memory to accept and the threads to use. The default
/// accepts any size and picks the threads by the work; for deltas from untrusted sources set
/// [`DecodeOptions::max_output`] and [`DecodeOptions::max_memory`].
///
/// ```
/// let base = b"hello";
/// let delta = ndelta::encode(base, b"hello, world");
/// let options = ndelta::DecodeOptions::default().max_output(1 << 20).threads(1);
/// assert_eq!(ndelta::decode_with(base, &delta, options).unwrap(), b"hello, world");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeOptions {
    max_output: usize,
    /// [`DecodeOptions::max_memory`] (`usize::MAX`: none).
    max_memory: usize,
    threads: usize,
    /// [`DecodeOptions::stream_ahead`].
    ahead: usize,
    /// [`DecodeOptions::xz_memory`], MiB (all ones: any).
    xz_mib: u32,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeOptions {
    /// Any size, threads by the work.
    #[must_use]
    pub const fn new() -> Self {
        Self { max_output: usize::MAX, max_memory: usize::MAX, threads: 0, ahead: DECODE_AHEAD, xz_mib: XZ_MEMORY_MIB }
    }

    /// Refuse deltas that would rebuild more than `bytes` (the delta's own output, or a version
    /// of a history it needs) with [`Error::TooLarge`], before doing their work: for deltas from
    /// untrusted sources, as a few bytes of delta can describe gigabytes.
    ///
    /// This bounds the output only. The memory a delta can make a decode take besides it (a
    /// container's expanded new data, a layer's intermediate data, the compressor tables of the
    /// xz and zstd streams it rebuilds, the versions of a history) is bounded by
    /// [`Self::max_memory`]: for untrusted deltas set both.
    ///
    /// The limit bounds the output, not the time. Decoding takes about as long as the output is
    /// large, except where the delta has the decoder compress data again as the tool that made
    /// it did: zstd frames of that tool's high levels and xz streams at a few MB/s (deflate
    /// faster). So a delta near a limit of gigabytes can keep a decoder busy for minutes.
    #[must_use]
    pub const fn max_output(self, bytes: usize) -> Self {
        Self { max_output: bytes, ..self }
    }

    /// Refuse deltas that would make a decode take more than `bytes` of memory besides its
    /// output, what it finds in the base and each thread's fixed state, with [`Error::TooLarge`]
    /// before it is allocated (default `None`: no limit). For deltas from untrusted sources,
    /// with [`Self::max_output`].
    ///
    /// The heap a decode call takes at its peak is at most `bytes + T * W + E + O`:
    ///
    /// - `T`: the threads it decodes on ([`Self::threads`], or one per core); up to twice as
    ///   many less one where a segmented delta's archive entries decode on all of them beside
    ///   its other segments;
    /// - `W` = 8 MiB, the most a thread's fixed state takes: the range and literal coders and
    ///   their models, the tables of approximate copies, inflating, deflating with zlib's
    ///   settings, and the last block a rebuilt stream writes past the room left for it (measured
    ///   at most 5.6 MiB); 64 MiB for a thread decoding with the context-mixing model (level 6,
    ///   measured at most 40 MiB);
    /// - `E`: three times what the compressed streams found in the base expand to, a stream the
    ///   scan gives up on counted as far as its limit for one stream (once: one container
    ///   layer's scan at a time), and the tables layers make: at most 33 bytes for
    ///   each byte of the base (the expanded base, the PNG chunks found in it, at most 12 a
    ///   byte as a chunk's type is 4 bytes long) and 64 for each byte of the delta (the
    ///   segments, pieces and runs it declares, each in a byte at least);
    /// - `O`: the output, with the room decoders make (64 bytes, and 2 MiB more from 1 MiB on);
    ///   for a stream decoder the segments decoding and decoded ahead (two a thread and one,
    ///   and [`Self::stream_ahead`]; all of them while it reads a filter's headers from a
    ///   segment after them), the output where it undoes a filter at the end, and a delta of
    ///   layers it reads whole (three times its length while it grows).
    ///
    /// Everything else whose size the delta sets is taken from one budget of `bytes` for the
    /// call, whole for each step and before it is allocated: a container's scan of a base another
    /// layer made rather than the caller's bytes untouched (a filter's copy or the base it filters
    /// in place, a DEX base renumbered as the new file, the word layer's rewritten base, the call-site rows,
    /// a history's versions joined or rebuilt, base64's expanded base, a font's transformed one:
    /// its copy and chunk index, and three
    /// times its streams' plain text, a stream stopped past a third of what is left), its inner
    /// delta output and the streams it rebuilds (three times the room the new data leaves them:
    /// one at a time, each stopped once past it), the tables and windows of the xz and zstd compressors it runs
    /// again (their level is the delta's), each copy or transform of the base a layer makes (a
    /// filter's copy, base64's runs expanded, a font's tables, the words layer's dictionary and
    /// rewritten base as they are made, the call-site rows, the base before a
    /// zstd frame), the tables layers make from the output (the unwind filters' and call-site
    /// tables, the span of a table a stream decoder restores, the page hashes a stream decoder
    /// holds for signed images, the pieces of a level-0 delta it
    /// writes), the literals a segment holds apart from its copies, a layer's inner output, an
    /// archive entry's output, a history's versions. A
    /// step that needs more than `bytes` beside what the layers outside it hold fails with
    /// [`Error::TooLarge`], on any number of threads alike; one that fits waits for other
    /// threads to give memory back, so the output and the errors are those of one thread. With
    /// a limit, a container scans its base and rebuilds its streams on one thread, mutable signed
    /// streaming decodes (`decode_stream_mut`, `decode_mapped_mut`) run segments on one thread,
    /// and archive entries holding memory decode one at a time (the work inside each still on all
    /// threads).
    #[must_use]
    pub const fn max_memory(self, bytes: Option<usize>) -> Self {
        Self { max_memory: unlimited(bytes), ..self }
    }

    /// Threads a decode may use. 0, the default: one per few milliseconds of decoding work
    /// (estimated from the delta's segments: a large delta of the fast layout gets a thread
    /// per several segments, one of approximate copies a thread per segment), at most one per
    /// core, which saves CPU time (for servers decoding many deltas at once) where threads
    /// would gain little; a count: up to that many (one per core: the shortest wall time). The
    /// output is the same either way. Without the `std` feature decoding uses one thread.
    #[must_use]
    pub const fn threads(self, threads: usize) -> Self {
        Self { threads, ..self }
    }

    /// The decoded bytes a stream decoder (`decode_stream` and the others writing as they
    /// decode) holds ahead of its writing, beyond a segment a thread (default 64 MiB, at least a
    /// segment; `None`: a segment more a thread): they let threads that finish early go on while
    /// an earlier segment is still decoding, but each holds its output until it is written.
    /// Where writing is the bottleneck (a copy into the file cache) more gains nothing; on many
    /// cores with uneven segments more can keep threads busy, at that much more memory.
    #[must_use]
    pub const fn stream_ahead(self, bytes: Option<usize>) -> Self {
        Self { ahead: unlimited(bytes), ..self }
    }

    /// Memory for more threads rebuilding an xz stream (default 1 GiB; `None`: any): at the
    /// xz tools' high presets each takes some 700 MiB, so the default rebuilds `xz -9`
    /// streams on one thread. The output is the same on any number of threads. Kept in whole
    /// MiB; it applies to the decode's own threads too (a container inside a streamed archive's
    /// entry, versions of a history). [`Limits::xz_memory`] is the encoder's.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // checked
    pub const fn xz_memory(self, bytes: Option<usize>) -> Self {
        let mib = match bytes {
            Some(b) if ((b >> 20) as u64) < u32::MAX as u64 => (b >> 20) as u32,
            Some(_) => u32::MAX - 1,
            None => u32::MAX,
        };
        Self { xz_mib: mib, ..self }
    }

    /// Runs `f` with this thread's decodes using the threads asked for, given the decode's
    /// limits.
    pub(crate) fn run<T>(self, f: impl FnOnce(Lim<'_>) -> T) -> T {
        // The threads' full range on 32-bit targets (more than 2^32 on 64-bit: as many).
        let threads = u32::try_from(self.threads).unwrap_or(u32::MAX);
        let _scope = ThreadsScope::new(u64::from(threads) | u64::from(self.xz_mib) << 32);
        #[cfg(feature = "std")]
        let _ahead = AheadScope(DECODE_AHEAD_ASKED.replace(self.ahead));
        let budget = sync::Budget::new(self.max_memory);
        let mem = sync::Mem::root(&budget);
        f(mem.lim(self.max_output))
    }
}

/// See [`set_output_pages`].
static OUTPUT_PAGES: sync::Once<fn(&mut [core::mem::MaybeUninit<u8>])> = sync::Once::new();

/// Not part of the public API (hidden): the command-line tool's memory hook, process-wide. Sets
/// a function that decodes in this process call on the room they reserve for decoded output,
/// before writing it; the first call sets it, later ones change nothing. A program
/// can have the system back that room with memory at once (on Linux,
/// `madvise(MADV_POPULATE_WRITE)`) rather than page by page as it is written. Output and
/// deltas are the same either way.
#[doc(hidden)]
pub fn set_output_pages(prepare: fn(&mut [core::mem::MaybeUninit<u8>])) {
    OUTPUT_PAGES.get_or_init(|| prepare);
}

/// Calls the function [`set_output_pages`] set, if any, on `room`.
pub(crate) fn prepare_output(room: &mut [core::mem::MaybeUninit<u8>]) {
    if let Some(prepare) = OUTPUT_PAGES.get() {
        prepare(room);
    }
}

/// See [`set_input_release`].
#[cfg(feature = "std")]
static INPUT_RELEASE: sync::Once<fn(&[u8])> = sync::Once::new();

#[cfg(feature = "std")]
std::thread_local! {
    // Set while this thread decodes a delta the stream decoder read into memory of its own
    // ([`ReleaseScope`]).
    static RELEASING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Not part of the public API (hidden): the command-line tool's memory hook, process-wide. Sets
/// a function the stream decoders ([`decode_stream`] and the others) call on parts of a
/// delta they have read into memory of their own, once the decode has read them for the last
/// time (the literal blocks of a one-stream fast-layout delta, as it is decoded); the first
/// call sets it, later ones change nothing. The decoder does not read those parts again, so the
/// program may give their pages back to the system at once: a one-stream delta of compressed data
/// is mostly literals, held with the whole output until the end. Deltas the program passes in
/// memory are never given ([`decode_mapped_mut`]'s are).
///
/// The function must leave the bytes of `part` as they are: they are still borrowed (`&[u8]`),
/// and changing them is undefined behaviour. It may drop pages that read back unchanged, such as
/// those of a private mapping of a file that was never written (the command-line tool's mapped
/// delta, `madvise(MADV_DONTNEED)` on Linux), not anonymous memory (which would read back as
/// zeros).
#[cfg(feature = "std")]
#[doc(hidden)]
pub fn set_input_release(release: fn(&[u8])) {
    INPUT_RELEASE.get_or_init(|| release);
}

/// Calls the function [`set_input_release`] set, if any, on `part` (of the delta being decoded,
/// read for the last time) within a [`ReleaseScope`] on this thread.
pub(crate) fn release_input(part: &[u8]) {
    #[cfg(feature = "std")]
    if RELEASING.get()
        && let Some(release) = INPUT_RELEASE.get()
    {
        release(part);
    }
    #[cfg(not(feature = "std"))]
    let _ = part;
}

/// While it lives, this thread's decodes give the parts of their delta they have read for the
/// last time to [`release_input`]: for a delta in memory the stream decoder owns, decoded once
/// and dropped after.
#[cfg(feature = "std")]
pub(crate) struct ReleaseScope(());

#[cfg(feature = "std")]
impl ReleaseScope {
    pub(crate) fn new() -> Self {
        RELEASING.set(true);
        Self(())
    }
}

#[cfg(feature = "std")]
impl Drop for ReleaseScope {
    fn drop(&mut self) {
        RELEASING.set(false);
    }
}

/// Encoder settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // independent switches
pub struct Options {
    level: u8,
    threads: usize,
    /// Whether the container layer may expand streams of up to 4 GiB plain text (else 256 MiB,
    /// 1 GiB over all): for a stream's changed archive entries.
    pub(crate) big_streams: bool,
    /// The layer switches ([`Options::containers`], [`Options::base64`], [`Options::xz_high`],
    /// [`Options::fonts`], [`Options::codesign`], [`Options::call_sites`],
    /// [`Options::zstd_after`]), two bits each ([`SW_CONTAINERS`]).
    switches: u16,
    /// Text literals with seeded order-2 contexts: level 6, also in the lower levels' parses
    /// it tries.
    order2: bool,
    /// Whether xz streams are expanded (the `xz` feature, from level 4: see `xz_high`).
    xz: bool,
    /// Whether zstd frames are expanded (the `zstd` feature, from level 2).
    zstd: bool,
    /// Whether zstd frames of the tool's high levels are expanded too (level 6, or asked for).
    zstd_high: bool,
    /// Whether DEX and class files are renumbered (the `jvm` feature).
    jvm: bool,
    /// Whether deflate streams zlib did not write are rebuilt from corrections (the
    /// `corrections` feature).
    corrections: bool,
    /// Whether level 6 may code literals by context mixing (the `cm` feature).
    cm: bool,
    /// Level 4: level 5's parse, once (no lower level tried), without mixed literals.
    single: bool,
    /// Levels 4 and 5: the stretch rule (`encode::Shared::stretch_high`) in every body this
    /// level codes (its own parse and the lower levels' bodies), with the long indexes and the
    /// suffix array consulted; not under level 6, where a lost copy grew a package's delta 2.7%.
    stretch_high: bool,
    /// A lower level's body coded for a higher one, which keeps the smallest body: its choices
    /// that only the level's own decoding speed asks for are left out ([`encode::Config::fallback`]).
    fallback: bool,
    /// Whether text may be rewritten with the base's vocabulary (the word layer, levels 5-6).
    #[cfg_attr(not(feature = "words"), allow(dead_code))]
    words: bool,
    /// After a history: earlier versions the encoder considers besides the one before, bytes of
    /// them, and versions a delta names besides the one before (`usize::MAX`: no limit);
    /// [`Options::history_window`], [`Options::history_bytes`], [`Options::history_refs`].
    pub(crate) history_window: usize,
    pub(crate) history_bytes: usize,
    pub(crate) history_refs: usize,
    /// The size and memory limits ([`Options::limits`]; default [`Limits::new`]).
    limits: Limits,
    /// [`Options::max_slowdown`] and [`Options::search_depth`], packed (one field: `Options` is
    /// copied by value throughout the encoder): bits 0-15 the cap asked for (percent of the
    /// fastest candidate's; 0 none), 16-22 the level it was asked at ([`Options::own_level`]),
    /// 23 whether one was asked for, 24-31 how many times as far the parser searches (0: 1).
    tuning: u32,
    /// Whether the delta carries a check value of the new data ([`check`]).
    pub(crate) check: bool,
    /// Offers native dictionary words at identifier parts, including in lower-level trials.
    word_parts: bool,
    /// Whether the new data is text whatever its bytes look like (the word layer's inner
    /// delta).
    text: bool,
    /// Modelled cycles of the decoding around this delta (a layer's own work), which the
    /// level's cap on its decoding time counts ([`encode::Config::outer_work`]).
    outer_work: u64,
    /// The bytes of the caller's input a layer expanded into this delta's data (0: none),
    /// whose size bounds the index ([`encode::Config::with_expansion`]).
    expanded_from: usize,
    /// Nonzero where this encode is one side of [`encode_inner`]'s weighing of level 6's own
    /// delta against level 5's ([`level_below_own`]): the layers inside it do not weigh again, and
    /// level 6's own side codes as [`Weigh`] says.
    weighed: u8,
}

impl Options {
    /// Highest level.
    pub const MAX_LEVEL: u8 = 6;

    /// Default options (`Options::level(3)`).
    #[must_use]
    pub const fn new() -> Self {
        Self::level(DEFAULT_LEVEL)
    }

    /// Effort: 0 decodes fastest (raw operations, about half of gdelta's size), 1 is the
    /// fastest of the compressed levels, 2 parses as 3 but codes for fast decoding as level 1
    /// does (deltas 5–20% larger than level 3's, decoded about three times as fast), 3 is the
    /// default, 4 parses as 5 once and codes literals as 3 does (text as small as level 5's
    /// at about 1.5 times its encoding speed; fonts and images 1–2% larger, decoded about 1.5
    /// times as fast), 5 makes small deltas (it also rewrites ARM64 branches) and 6 the smallest,
    /// coding text literals by context mixing (deltas of changed text about 4% smaller, decoded
    /// two to six times as slowly) and expanding xz archives and the zstd tool's high levels
    /// (below level 6 with [`Options::xz_high`] and [`Options::zstd_high`], wherever containers
    /// are expanded). Above 6 means 6.
    /// The decoder does not need to know the level.
    #[must_use]
    pub const fn level(level: u8) -> Self {
        let stretch_high = matches!(level, 4 | 5);
        let (level, single) = match level {
            0..=3 => (level, false),
            4 => (5, true),
            5 => (5, false),
            _ => (Self::MAX_LEVEL, false),
        };
        Self {
            level,
            single,
            stretch_high,
            fallback: false,
            threads: 0,
            big_streams: false,
            switches: 0,
            order2: level > 5,
            xz: true,
            zstd: true,
            zstd_high: level >= Self::MAX_LEVEL,
            jvm: true,
            corrections: true,
            cm: true,
            words: level >= 5 && !single && cfg!(feature = "words"),
            check: false,
            history_window: usize::MAX,
            history_bytes: history::DEFAULT_HISTORY_BYTES,
            history_refs: history::DEFAULT_HISTORY_REFS,
            limits: Limits::new(),
            tuning: 0,
            word_parts: level == 5,
            text: false,
            outer_work: 0,
            expanded_from: 0,
            weighed: 0,
        }
    }

    /// Whether long runs of base64 text (images in notebooks and HTML, e-mail attachments) are
    /// decoded before the delta and encoded again after it, where that makes it smaller (the
    /// `base64` feature). By default from level 2; `true` at any level, `false` at none.
    /// [`Limits::base64_share`] bounds where it is tried.
    #[must_use]
    pub const fn base64(self, base64: bool) -> Self {
        self.with_switch(SW_BASE64, base64)
    }

    /// Whether xz streams are delta-coded by their contents (on by default with the `xz`
    /// feature: at level 6, and below level 6 wherever containers are expanded with
    /// [`Options::xz_high`]). Off for receivers built with `containers` but without `xz`.
    #[must_use]
    pub const fn xz(self, xz: bool) -> Self {
        Self { xz, ..self }
    }

    /// Whether zstd frames are delta-coded by their contents (on by default with the `zstd`
    /// feature): frames the zstd tool wrote at its default level 3 or level 4 (from level 2)
    /// or at levels 16 to 21 (see [`Options::zstd_high`]) are rebuilt byte for byte. Off for
    /// receivers built with `containers` but without `zstd`.
    #[must_use]
    pub const fn zstd(self, zstd: bool) -> Self {
        Self { zstd, ..self }
    }

    /// Whether zstd frames the tool wrote at its high levels, 16 to 21 (`.pkg.tar.zst`
    /// packages are level 20), are delta-coded by their contents too: on at level 6, off
    /// below unless asked for. Their deltas are about a third of the size (28 Arch package
    /// updates at level 5: 0.28x), but the decoder compresses the frames again as the zstd
    /// tool did, at 1–6 MB/s against about 300 MB/s for the plain delta, which pays only on
    /// links slower than about 10 Mbit/s. Needs [`Options::zstd`].
    #[must_use]
    pub const fn zstd_high(self, zstd_high: bool) -> Self {
        Self { zstd_high, ..self }
    }

    /// Whether xz streams are delta-coded by their contents: by default at level 6 only;
    /// `true` wherever containers are expanded ([`Options::containers`]), `false` at none. As with the zstd
    /// tool's high levels ([`Options::zstd_high`]), the decoder compresses the streams again as
    /// the xz tools did, at their slow presets, which pays only on slow links. Needs
    /// [`Options::xz`].
    #[must_use]
    pub const fn xz_high(self, xz_high: bool) -> Self {
        self.with_switch(SW_XZ_HIGH, xz_high)
    }

    /// Whether DEX files (Android) and Java class files (in jars and apks) have the base's
    /// references renumbered as the new file numbers them before the delta (on by default
    /// with the `jvm` feature). Off for receivers built without `jvm`.
    #[must_use]
    pub const fn jvm(self, jvm: bool) -> Self {
        Self { jvm, ..self }
    }

    /// Whether deflate streams that zlib did not write (other compressors' gzip and zip
    /// entries, roughly a quarter of compressed archive bytes in practice) are rebuilt from
    /// corrections to a prediction of their tokens (on by default with the `corrections`
    /// feature); without, only streams zlib wrote are expanded. Off for receivers built
    /// without `corrections`.
    #[must_use]
    pub const fn corrections(self, corrections: bool) -> Self {
        Self { corrections, ..self }
    }

    /// Whether text is rewritten with the base's own vocabulary before the delta (on by
    /// default at levels 5 and 6 with the `words` feature): words the base uses often become
    /// one- or two-byte codes, so new text made of them is coded as short literals rather than
    /// short copies. Text with much new writing: deltas 1–3% smaller (median per file), decoded
    /// with about 15–45% more instructions; the encoder tries it only where enough new text is
    /// made of the base's words. Off for receivers built without `words`.
    #[must_use]
    pub const fn words(self, words: bool) -> Self {
        Self { words, ..self }
    }

    /// Whether the delta ends with a check value of the new data, 4 bytes (5 with its first
    /// byte; off by default): the decoder compares the data it rebuilt with it and refuses wrong
    /// data ([`Error::Mismatch`]): a delta decoded against a different base, or damaged. For
    /// deltas stored or sent without a hash of their own. Costs a decode about 0.05 ms per MB
    /// (on near-identical data, decoded about as fast as copied, up to 2-3 times as long).
    #[must_use]
    pub const fn check(self, check: bool) -> Self {
        Self { check, ..self }
    }

    /// After a history, how many earlier versions besides the one before the encoder considers:
    /// the last `n` (`Some(0)`: only the version before), or `None`, the default, every version
    /// given. Each one considered is rebuilt (where given as a delta) and fingerprinted, so a cap
    /// bounds the encode's time and memory on long histories. A [`Chain`] keeps the versions
    /// these limits allow, when it writes and when it reads: one that reads deltas needs limits at
    /// least as large as their encoder's (or `None`), else a delta naming an older version asks
    /// for it ([`Error::NeedsEarlier`]). The format names versions at any distance: these are
    /// encoder settings. [`crate::history_window`] gives the count for a set of options.
    #[must_use]
    pub const fn history_window(self, n: Option<usize>) -> Self {
        Self { history_window: unlimited(n), ..self }
    }

    /// After a history, how many bytes of earlier versions besides the one before the encoder
    /// considers (and a [`Chain`] keeps), nearest first: it stops before the version that would
    /// pass them (`Some(0)`: only the version before; `None`: no limit but memory). Default 1 GiB:
    /// the versions considered are held whole while the delta is made (rebuilt where given as
    /// deltas), so this bounds the encode's memory on huge files; most histories stay far below it.
    #[must_use]
    pub const fn history_bytes(self, n: Option<usize>) -> Self {
        Self { history_bytes: unlimited(n), ..self }
    }

    /// After a history, how many earlier versions a delta names at most besides the one before
    /// (`Some(0)`: none, the delta is against the version before; `None`: no limit). Default 7:
    /// the encoder codes the new data against the versions it names joined, as well as against
    /// the version before alone, and keeps the smaller delta, so each one named adds to the
    /// encode's time and memory, and costs a little in every copy's distance from the others;
    /// it names a version only where that supplies parts of the new data the others lack.
    #[must_use]
    pub const fn history_refs(self, n: Option<usize>) -> Self {
        Self { history_refs: unlimited(n), ..self }
    }

    /// Whether the container layer may expand streams of up to 4 GiB of plain text, 4 GiB over
    /// all (the format's big-streams flag), rather than 256 MiB and 1 GiB over all (default
    /// `false`): large compressed streams then shrink to the delta of their contents, at up to
    /// a few times their plain size in memory, while encoding and while decoding. The stream
    /// encoder sets it for the zip entries it expands ([`Limits::archive_max_plain`]); an
    /// archive encoded with it is coded in memory whatever its size
    /// ([`Limits::archive_stream_from`] does not apply).
    #[must_use]
    pub const fn big_streams(self, big_streams: bool) -> Self {
        Self { big_streams, ..self }
    }

    /// The parser searches `depth` times as far as the level does (1 to 16, clamped; default
    /// 1): more ways in its hashed indexes, more suffix array candidates, a longer match before
    /// it stops looking, more misses before it skips ahead. Encoding takes up to about that many
    /// times as long and the index tables' ways that much memory each; deltas become slightly
    /// smaller on repetitive data, and decode as fast.
    #[must_use]
    pub const fn search_depth(self, depth: u8) -> Self {
        // 1, the default, packed as the default is (0): options that do the same compare equal.
        let depth = if depth <= 1 { 0 } else if depth > 16 { 16 } else { depth };
        Self { tuning: self.tuning & 0x00ff_ffff | (depth as u32) << 24, ..self }
    }

    /// The encoder's size and memory limits ([`Limits`]; default [`Limits::new`]): each bounds
    /// encoding time or memory, and can be raised or removed.
    ///
    /// ```
    /// let options = ndelta::Options::level(5).limits(ndelta::Limits::new().index_bits(28));
    /// # let _ = options;
    /// ```
    #[must_use]
    pub const fn limits(self, limits: Limits) -> Self {
        Self { limits, ..self }
    }

    /// The limits in force.
    pub(crate) const fn lim(&self) -> &Limits {
        &self.limits
    }

    /// The cap on a delta's decoding time: a smaller coding (context mixing, approximate copies,
    /// a layer, one stream rather than segments) is taken only where its modelled decoding time
    /// is at most `percent` of the fastest candidate's (at least 100). `None` takes it whatever
    /// its decoding time. Default: the level's cap, 125 at levels 1-3 (decoding speed first),
    /// 150 at level 4, 400 at level 5 and 1000 at level 6.
    ///
    /// The cap only refuses: at levels 1-3 a slower coding must also pay for its time in size,
    /// at a price that defines those levels and stays. For size first whatever the decoding
    /// time, take level 5 or 6 with no cap. It applies to the level's own codings: the lower
    /// levels' bodies a level weighs against them keep their own caps, so passing the level's
    /// default changes nothing.
    #[must_use]
    #[cfg(not(ndelta_knobs))]
    pub const fn max_slowdown(self, percent: Option<u16>) -> Self {
        self.slowdown_cap(percent, encode::level_slowdown_cap(self.own_level()))
    }

    /// [`Options::max_slowdown`] in research builds (not `const`): the cap the level has unasked
    /// is `NDT_SLOWCAP`'s where that is set (0: none), so a cap asked for is kept as asked
    /// wherever it differs from that, also the level's own, and overrides the knob.
    #[must_use]
    #[cfg(ndelta_knobs)]
    pub fn max_slowdown(self, percent: Option<u16>) -> Self {
        let own = encode::level_slowdown_cap(self.own_level());
        // As the level's configuration reads the knob.
        self.slowdown_cap(percent, u16::try_from(tune::get("SLOWCAP", own.into())).unwrap_or(u16::MAX))
    }

    /// [`Options::max_slowdown`]; the cap the level has unasked, `unasked`, packed as none asked
    /// (it does the same, so that options that do the same compare equal).
    const fn slowdown_cap(self, percent: Option<u16>, unasked: u16) -> Self {
        let cap = match percent {
            Some(p) if p < 100 => 100,
            Some(p) => p,
            None => 0,
        };
        if cap == unasked {
            return Self { tuning: self.tuning & 0xff00_0000, ..self };
        }
        Self { tuning: self.tuning & 0xff00_0000 | 1 << 23 | (self.own_level() as u32) << 16 | cap as u32, ..self }
    }

    /// Whether level 6 codes literals by context mixing (on by default with the `cm` feature;
    /// without it level 6 codes them as level 5 does, decoding faster). Off for receivers
    /// built without `cm`.
    #[must_use]
    pub const fn cm(self, cm: bool) -> Self {
        Self { cm, ..self }
    }

    /// Whether corrections may be used: asked for and built in.
    #[cfg_attr(not(feature = "containers"), allow(dead_code))]
    pub(crate) const fn corrections_ok(self) -> bool {
        self.corrections && cfg!(feature = "corrections")
    }

    /// Whether TrueType fonts have their outlines (`glyf` and `loca`) turned into streams by
    /// field, as WOFF2 does, before the delta (the `fonts` feature; kept only where the delta
    /// comes out smaller). By default from level 3; `true` at any level, `false` at none. Off
    /// for receivers built without `fonts`.
    #[must_use]
    pub const fn fonts(self, fonts: bool) -> Self {
        self.with_switch(SW_FONTS, fonts)
    }

    /// Whether the page hashes of signed Mach-O executables are left out of the delta and
    /// computed again by the decoder, where that saves bytes: SHA-256 over the
    /// whole image, about as long as decoding a level 3 delta of it. By default from level 3
    /// (at level 3 weighed against its decoding time, by size alone above); `true` at any level
    /// (by size alone where the level would not take it), `false` at none.
    #[must_use]
    pub const fn codesign(self, codesign: bool) -> Self {
        self.with_switch(SW_CODESIGN, codesign)
    }

    /// Whether executables' tables of call sites (exception handling's call-site records) are
    /// coded against the base's (the call-site layer). By default from level 3; `true` at any
    /// level, `false` at none.
    #[must_use]
    pub const fn call_sites(self, call_sites: bool) -> Self {
        self.with_switch(SW_CALL_SITES, call_sites)
    }

    /// Whether mostly new binary data (fonts with new outlines, variable fonts) may be coded as
    /// one zstd frame compressed after the base where that is clearly smaller than the delta
    /// (the `zstd` feature; the frame decodes about as fast as level 1's delta). By default at
    /// level 2; `true` at any level from 1 (level 0 writes raw operations only), `false` at
    /// none. Tried for base and new data together up to [`Limits::zstd_after_max`]; needs
    /// [`Options::zstd`].
    #[must_use]
    pub const fn zstd_after(self, zstd_after: bool) -> Self {
        self.with_switch(SW_ZSTD_AFTER, zstd_after)
    }

    /// Whether the DEX and class maps may be used: asked for and built in.
    pub(crate) const fn jvm_maps(self) -> bool {
        self.jvm && cfg!(feature = "jvm")
    }

    /// Whether the contents of compressed containers (gzip members, zip entries such as in
    /// `.jar`, `.apk` and `.docx` files) are delta-coded instead of their compressed bytes (the
    /// `containers` feature). By default from level 2, but in executables from level 3:
    /// rebuilding the streams costs about as much time as compressing them again. `true` at
    /// any level from 1 (level 0 writes raw operations only), `false` at none.
    #[must_use]
    pub const fn containers(self, containers: bool) -> Self {
        self.with_switch(SW_CONTAINERS, containers)
    }

    /// The level as a user picks it (4 is level 5's parse once, [`Options::single`]).
    #[allow(clippy::cast_lossless)] // const
    const fn own_level(self) -> u8 {
        self.level | (self.single as u8) << 3
    }

    /// [`Options::xz_high`] for this encode's bodies and sides at `level`: on where this level
    /// takes xz streams and `level` is above the default (as the switch was a level's setting,
    /// copied to them, which levels 1-3 never applied).
    const fn xz_high_at(self, level: u8) -> bool {
        Self::layer(self.switch(SW_XZ_HIGH), self.level >= Self::MAX_LEVEL) && level > DEFAULT_LEVEL
    }

    /// Layer switch `k` ([`SW_CONTAINERS`] and the others): `None` where the level decides.
    pub(crate) const fn switch(self, k: u32) -> Option<bool> {
        match (self.switches >> (2 * k)) & 3 {
            0 => None,
            v => Some(v == 3),
        }
    }

    /// The same with switch `k` set to `on`.
    #[allow(clippy::cast_lossless)] // const
    const fn with_switch(self, k: u32, on: bool) -> Self {
        Self { switches: self.switches & !(3 << (2 * k)) | (2 + on as u16) << (2 * k), ..self }
    }

    /// The options for the call-site layer's inner delta: neither layer the grammar refuses
    /// below it (filter 14, filter 8), however deep. Its zeroed tables read as tables again, so
    /// a container or base64 layer below coded them a second time (release review 2).
    const fn below_call_sites(self) -> Self {
        self.call_sites(false).codesign(false)
    }

    /// Whether a layer switch is on: as asked, else `level_on` (the level's choice).
    #[cfg_attr(not(feature = "containers"), allow(dead_code))]
    pub(crate) const fn layer(switch: Option<bool>, level_on: bool) -> bool {
        match switch {
            Some(on) => on,
            None => level_on,
        }
    }

    /// The options for a delta inside a layer whose own decoding takes `cycles` (modelled), on
    /// top of any around it already.
    #[cfg_attr(not(any(feature = "containers", feature = "fonts")), allow(dead_code))]
    pub(crate) const fn outer_work(self, cycles: u64) -> Self {
        Self { outer_work: self.outer_work.saturating_add(cycles), ..self }
    }

    /// The options for a delta of data a layer expanded from `len` bytes of the caller's input
    /// (the outermost layer's, where layers nest).
    #[cfg_attr(not(feature = "containers"), allow(dead_code))]
    pub(crate) const fn expanded_from(self, len: usize) -> Self {
        Self { expanded_from: if self.expanded_from == 0 { len } else { self.expanded_from }, ..self }
    }

    /// Threads to use; 0 (the default) uses every available core. Large inputs are split into
    /// segments that are coded, and decoded, in parallel. The split is made for a fixed number
    /// of jobs, not for the threads, so the delta is the same at every thread count and on every
    /// machine; the threads only change how fast it is written.
    #[must_use]
    pub const fn threads(self, threads: usize) -> Self {
        Self { threads, ..self }
    }
}

impl Options {
    fn thread_count(self) -> usize {
        match tune::get("THREADS", self.threads) {
            0 => threads_available(),
            n => n,
        }
    }

    /// Threads to code deltas at `levels` (the largest job first) of `len` bytes of new data
    /// at once: this one for the first, and one more for each other expected to take at least
    /// `THREAD_WORTH` times as long as starting a thread; the others wait for a free one. Small
    /// inputs code them one after another.
    fn job_threads(self, len: usize, levels: &[u8]) -> usize {
        let worth = levels
            .iter()
            .skip(1)
            .filter(|&&level| {
                let ns = BODY_NS_PER_KIB[usize::from(level.min(Self::MAX_LEVEL))].saturating_mul(len / 1024);
                ns >= THREAD_WORTH * THREAD_START_NS
            })
            .count();
        self.thread_count().min(1 + worth)
    }

    /// The options with the research level override applied.
    fn tuned(self) -> Self {
        let level =
            u8::try_from(tune::get("LEVEL", usize::from(self.level))).unwrap_or(DEFAULT_LEVEL);
        Self { level, ..self }
    }

    /// The settings of a lower level's body coded for this level ([`Options::fallback`]): with
    /// that level's identifier word parts (`Options::level`), so that a level's candidates hold
    /// what the level below codes (level 6's level 5 body had no word parts: with them, level 6
    /// larger than level 5 on 13 of 300 tuning text pairs instead of 21; 19 of its deltas smaller,
    /// 1 larger). Word parts stay where this level offers them in its lower-level trials;
    /// the literal contexts stay this level's (level 6's order-2 ones in its level 5 body: that
    /// body is smaller with them, at a third of level 6's encode). Research: `NDT_LOWERSAME=0` as
    /// before (this level's settings), `2` also the lower level's literal contexts.
    fn lower(self, level: u8) -> Self {
        let this = self.with_switch(SW_XZ_HIGH, self.xz_high_at(level));
        match tune::get("LOWERSAME", 1) {
            0 => Self { level, fallback: true, ..this },
            2 => Self { level, fallback: true, order2: level > 5, word_parts: self.word_parts || level == 5, ..this },
            _ => Self { level, fallback: true, word_parts: self.word_parts || level == 5, ..this },
        }
    }

    fn config(self) -> encode::Config {
        let cfg = encode::Config::level(self.level)
            .with_word_parts(self.word_parts)
            .with_outer_work(self.outer_work)
            .with_expansion(self.expanded_from, self.lim().get(limits::at::SUFFIX_ARRAY_BUDGET));
        let cfg = if self.single { cfg.single() } else { cfg };
        let cfg = if self.fallback { cfg.fallback() } else { cfg };
        let cfg = if self.cm && cfg!(feature = "cm") { cfg } else { cfg.without_cm() };
        let cfg = if self.text { cfg.as_text() } else { cfg };
        let cfg = if self.order2 { cfg.with_text_order2() } else { cfg };
        cfg.with_tunable(self.tunable(cfg.tunable()))
    }

    /// [`Options::limits`], [`Options::search_depth`] and [`Options::max_slowdown`] applied to
    /// a configuration's `tunable` values (outside [`Options::config`]'s chain, which a call
    /// with the whole configuration would make larger): the cap only at the level asked for
    /// (lower levels' bodies and sides keep their own).
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)] // the cap's 16 bits of `tuning`
    fn tunable(self, mut t: encode::Tunable) -> encode::Tunable {
        t.limit(&self.limits, self.expanded_from);
        t.depth = ((self.tuning >> 24) as usize).max(1);
        let asked = self.tuning & 1 << 23 != 0 && (self.tuning >> 16) & 0x7f == u32::from(self.own_level());
        if asked && !self.fallback {
            t.slowdown_cap = self.tuning as u16;
        }
        t
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::level(DEFAULT_LEVEL)
    }
}

/// [`Options`]'s layer switches ([`Options::switch`]), two bits each in one field (`Options` is
/// copied by value throughout the encoder): 0 the level decides, 2 off, 3 on.
pub(crate) const SW_CONTAINERS: u32 = 0;
pub(crate) const SW_BASE64: u32 = 1;
pub(crate) const SW_XZ_HIGH: u32 = 2;
pub(crate) const SW_FONTS: u32 = 3;
pub(crate) const SW_CODESIGN: u32 = 4;
pub(crate) const SW_CALL_SITES: u32 = 5;
pub(crate) const SW_ZSTD_AFTER: u32 = 6;

/// A limit as [`Options`] holds it: `None` is none (`usize::MAX`).
const fn unlimited(n: Option<usize>) -> usize {
    match n {
        Some(n) => n,
        None => usize::MAX,
    }
}

pub(crate) const DEFAULT_LEVEL: u8 = 3;

/// A container delta at most `1 / CONTAINER_SURE` of the new data's size is kept without
/// computing the plain delta.
pub(crate) const CONTAINER_SURE: usize = 16;

/// The size of the data `delta` rebuilds from a base of `base_len` bytes, read from its header.
/// It reads the headers of every layer, not the data inside them: a delta that decoding refuses
/// for its data (a check value, a stream's own bytes, bytes after its end) may still have a
/// length here.
///
/// # Errors
///
/// Returns an error if a header is malformed, or a layer inside it is one the format does not
/// allow there (FORMAT.md, "Layers inside layers"), or [`Error::NeedsEarlier`] for a delta made
/// after more versions than one.
pub fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    let delta = check::split(delta)?.0;
    layers::check_delta(delta, false)?;
    inner_len(base_len, delta)
}

/// Room for `len` elements whose count a delta declares (review 2, finding 5: a few bytes may
/// declare any length): reserved without a panic or an abort where the memory cannot be had, as
/// [`Error::TooLarge`]. Nothing is touched: where the memory is written, bound the count by what
/// the delta has produced instead.
#[cfg_attr(not(feature = "base64"), allow(dead_code))]
pub(crate) fn room<T>(len: usize) -> Result<Vec<T>, Error> {
    #[cfg(all(test, feature = "std"))]
    grow::faults::check()?;
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::TooLarge)?;
    Ok(v)
}

/// Room for `count` elements of `T`, reserved exactly, or too large where they are more than a
/// `Vec` holds or the system gives: a count a delta or a base declares, before anything else
/// bounds it (on 32-bit targets 16-byte entries counted by a 128 MiB delta asked for 2 GiB and
/// panicked with "capacity overflow"; council round 14). [`room`] by another name (C21: one
/// contract, no abort where the memory cannot be had).
#[inline]
pub(crate) fn held<T>(count: usize) -> Result<Vec<T>, Error> {
    room(count)
}

/// Room for `more` bytes more in `v`, reserved exactly: an encoder's output whose parts it holds
/// (32-bit targets: doubled past 1 GiB, it asked for more than a `Vec` holds and panicked). Where
/// it cannot be had it is as memory the system does not give (an abort): such output takes more
/// than the address space has with the parts.
#[cfg_attr(target_pointer_width = "64", allow(dead_code))] // 32-bit targets' only
pub(crate) fn exact_room(v: &mut Vec<u8>, more: usize) {
    if v.try_reserve_exact(more).is_err() {
        alloc::alloc::handle_alloc_error(core::alloc::Layout::new::<u8>());
    }
}

/// `n` times `k` in 64 bits: a length times a share or a margin, as the encoder's decisions
/// weigh them. In a 32-bit `usize` such products passed 32 bits from 43 MB on (a delta or a
/// window's code times 100) and wrapped, which took the wrong branch (council round 13 sweep).
pub(crate) const fn times(n: usize, k: usize) -> u64 {
    n as u64 * k as u64
}

/// `len` zero bytes for output a delta declares, as [`room`]: allocated zeroed (the pages are
/// the system's zero pages until written, as `vec![0; len]` has them), or [`Error::TooLarge`].
pub(crate) fn zeroed(len: usize) -> Result<Vec<u8>, Error> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let layout = core::alloc::Layout::array::<u8>(len).map_err(|_| Error::TooLarge)?;
    #[allow(unsafe_code)]
    // SAFETY: the layout has a non-zero size.
    let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        return Err(Error::TooLarge);
    }
    #[allow(unsafe_code)]
    // SAFETY: the global allocator gave `ptr` for `len` bytes of u8 (this layout, a slice's), all
    // of them initialized (zero); the box takes over the allocation, and the vector from it.
    Ok(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len)) }.into_vec())
}

/// What a delta needs and rebuilds, read from its headers without decoding it ([`inspect`] or
/// [`inspect_delta`]): what a store or tool decides on before decoding. Fields may be added.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// The bytes it rebuilds ([`decoded_len`]). `None` when the delta reads earlier versions
    /// (`versions_needed` above 1: the length of the one it is made against is not known here),
    /// when its length is read through a layer this build leaves out (one of `features`), or when
    /// called via [`inspect_delta`] on a base-relative delta whose header does not record the
    /// output length on its own.
    pub output_len: Option<usize>,
    /// The versions it reads: 1, the base alone; `n`, the `n` versions before the new one (a
    /// delta made after a history, [`Version`]).
    pub versions_needed: usize,
    /// Whether it carries a check value of the new data ([`Options::check`]), which decoding
    /// verifies.
    pub checked: bool,
    /// The Cargo features a decoder needs beyond the core, read from the headers: the same in
    /// every build, outermost first, each once ([`Error::MissingFeature`] names the same). Listed:
    /// what the layers on the way to the core delta need (`"containers"` and `"jvm"` for the
    /// renumbering of DEX and Java class files inside compressed archives, `"jvm"` for that of a
    /// DEX file, `"words"` for the word layer), what the last layer needs (`"fonts"`, `"base64"`,
    /// `"zstd"`, or `"containers"` and what its header names: `"xz"`, `"zstd"`, `"corrections"`),
    /// and `"cm"` where the core delta (whole, one of its segments, or the word layer's) codes
    /// literals by context mixing; then the same of a segmented core delta's archive entries (a
    /// streamed archive's changed entries). Not listed: what the deltas inside a font, base64 or
    /// container layer and the call-site layer's rows (executables' tables) need; their headers
    /// are checked as the decoders check them, and a decoder lacking a feature one of them needs
    /// names it when it meets it.
    pub features: Vec<&'static str>,
}

/// What `delta`, made against `base_len` bytes (the version just before the new one), needs
/// and rebuilds, read from its headers: nothing is decoded. The headers are read in a few passes
/// (the layer grammar, the lengths, the features), each in time linear in the delta's length.
/// Besides the report it allocates only scratch lists of what the headers count (the inner
/// deltas the layer grammar walks, a history layer's versions, a container's manifest, the maps
/// of DEX and Java class files in archives), in proportion to the delta's length.
///
/// ```
/// let base = b"version one\n".repeat(100);
/// let new = [&base[..], b"version two\n"].concat();
/// let delta = ndelta::encode_with(&base[..], &new, ndelta::Options::default().check(true));
/// let info = ndelta::inspect(base.len(), &delta).unwrap();
/// assert_eq!(info.output_len, Some(new.len()));
/// assert_eq!(info.versions_needed, 1);
/// assert!(info.checked);
/// ```
///
/// # Errors
///
/// As [`decoded_len`], for a malformed header or a layer the format does not allow where it
/// is, also below a history layer: there the inner delta's headers are checked as far as they
/// read without the earlier versions (a splice's fields and the lengths need them). A delta that
/// needs earlier versions, or a layer this build lacks, is described.
pub fn inspect(base_len: usize, delta: &[u8]) -> Result<Info, Error> {
    walk(Some(base_len), delta, None).map(|(info, _)| info)
}

/// Like [`inspect`], without needing `base_len`: inspects `delta`'s headers alone.
///
/// For layers whose header records the output length directly (containers, DEX/class container
/// remaps, fonts, base64, standalone zstd frames, and Mach-O/call-site filters wrapping one of
/// those), `Info::output_len` is `Some(len)`. For core, raw, splice, word, other filter, and
/// history deltas, `Info::output_len` is `None`.
///
/// Because format version 1 has no magic header, arbitrary non-delta bytes may parse as a splice
/// when `base_len` is omitted, and splice bounds or negative output lengths cannot be verified
/// without the base; `Ok` does not prove a file is a valid delta for a given base.
///
/// ```
/// let base = b"version one\n".repeat(100);
/// let new = [&base[..], b"version two\n"].concat();
/// let delta = ndelta::encode_with(&base[..], &new, ndelta::Options::default().check(true));
/// let info = ndelta::inspect_delta(&delta).unwrap();
/// assert_eq!(info.versions_needed, 1);
/// assert!(info.checked);
/// ```
///
/// # Errors
///
/// Returns an error for a malformed header or a layer the format does not allow where it is, as
/// far as the headers can be checked without `base_len` (splice fields and base-relative lengths
/// require the base).
pub fn inspect_delta(delta: &[u8]) -> Result<Info, Error> {
    walk(None, delta, None).map(|(info, _)| info)
}

/// Not part of the public API (hidden): the command-line tool's `info`. What `delta` is made of,
/// outermost layer first, the cargo features those layers need in a decoder (beyond the core),
/// and how many earlier versions it reads (1: the base alone). The layers inside a font, word,
/// base64, zstd or container layer are not described, but checked as the decoders check them
/// (FORMAT.md, "Layers inside layers"); a delta made from `base_len` bytes is described, and
/// refused where [`decoded_len`] refuses it.
///
/// # Errors
///
/// As [`decoded_len`], for a malformed header.
#[doc(hidden)]
pub fn describe(base_len: usize, delta: &[u8]) -> Result<(Vec<String>, Vec<&'static str>, usize), Error> {
    let mut layers = Vec::new();
    let (info, _) = walk(Some(base_len), delta, Some(&mut layers))?;
    Ok((layers, info.features, info.versions_needed))
}

/// Not part of the public API (hidden): the command-line tool's single-argument `info DELTA`
/// (without `BASE`). Validates headers with [`inspect_delta`] (including history inner deltas),
/// then collects layer names. Returns `(Info, layers, missing_feature)`.
///
/// # Errors
///
/// As [`inspect_delta`], for a malformed header.
#[doc(hidden)]
pub fn describe_delta(delta: &[u8]) -> Result<(Info, Vec<String>, bool), Error> {
    let (info, missing_feature) = walk(None, delta, None)?;
    let mut layers = Vec::new();
    let _ = walk(None, delta, Some(&mut layers))?;
    Ok((info, layers, missing_feature))
}

/// [`inspect`], [`inspect_delta`], [`describe`], and [`describe_delta`]: one walk over the
/// headers. A history layer's inner delta has its headers checked for [`inspect`] only:
/// [`describe`] answers as it always did, which the frozen corpus stores (`headers=`).
fn walk(base_len: Option<usize>, delta: &[u8], mut names: Option<&mut Vec<String>>) -> Result<(Info, bool), Error> {
    let (mut d, check) = check::split(delta)?;
    if check.is_some()
        && let Some(names) = names.as_deref_mut()
    {
        #[allow(clippy::disallowed_methods)] // one
        names.push("check value".into());
    }
    // What the decoders refuse of layers inside layers is refused, below a history layer too
    // (without the base), and what decoded_len refuses of the headers. A layer this build lacks
    // leaves the length unknown.
    layers::check_delta(d, true)?;
    let mut back = 1;
    let mut missing_feature = false;
    let output_len = if history::is_layer(d) {
        // The outermost layer (the grammar refuses it inside another). Its base is another
        // version, of a length not known here: the inner delta's headers are checked as far as
        // they read without it.
        let (refs, inner) = history::refs(d)?;
        back = refs.iter().copied().max().unwrap_or(1);
        if let Some(names) = names.as_deref_mut() {
            let refs: Vec<String> = refs.iter().map(|r| alloc::format!("{r}")).collect();
            #[allow(clippy::disallowed_methods)] // one
            names.push(alloc::format!("history (versions {} back)", refs.join(", ")));
        } else if !inner.is_empty() {
            match headers_len(None, inner) {
                Ok(_) => {}
                Err(Error::MissingFeature(_)) => missing_feature = true,
                Err(e) => return Err(e),
            }
        } else if d[0] == history::HISTORY_BYTE {
            // Only a reference byte stands alone (that version unchanged): this layer's inner
            // delta is cut off, as its decoder finds.
            return Err(Error::Truncated);
        }
        d = inner;
        None
    } else if let Some(base_len) = base_len {
        match inner_len(base_len, d) {
            Ok(len) => Some(len),
            Err(Error::MissingFeature(_)) => {
                missing_feature = true;
                None
            }
            Err(e) => return Err(e),
        }
    } else {
        match headers_len(None, d) {
            Ok(len) => len,
            Err(Error::MissingFeature(_)) => {
                missing_feature = true;
                None
            }
            Err(e) => return Err(e),
        }
    };
    let mut features = Vec::new();
    // A reference alone: the new data is that version itself.
    if !d.is_empty() || back == 1 {
        layer_chain(base_len, d, names, &mut features, true)?;
    }
    Ok((Info { output_len, versions_needed: back, checked: check.is_some(), features }, missing_feature))
}

/// Adds `feature` to `features` unless it is there.
fn need(features: &mut Vec<&'static str>, feature: &'static str) {
    if !features.contains(&feature) {
        #[allow(clippy::disallowed_methods)] // each feature once: ten at most
        features.push(feature);
    }
}

/// The layers of `d` (no check value, no history layer) from the outermost to its core delta or
/// a layer not looked into: their names into `names` where given, the features they need into
/// `features` ([`Info::features`]); with `entries`, also those of a segmented core delta's
/// archive entries (as far as their headers read: the grammar check passed them, and their
/// decoder names a fault).
fn layer_chain(base_len: Option<usize>, mut d: &[u8], mut names: Option<&mut Vec<String>>, features: &mut Vec<&'static str>, entries: bool) -> Result<(), Error> {
    // A layer's name, made only where names are asked for.
    macro_rules! name {
        ($layer:expr) => {
            if let Some(names) = names.as_deref_mut() {
                #[allow(clippy::disallowed_methods)] // a name a layer: layers nest a few deep at most (`layers::check_delta`)
                names.push($layer);
            }
        };
    }
    loop {
        let &first = d.first().ok_or(Error::Truncated)?;
        let outer: Option<(&str, &'static str)> = match first {
            font::FONT_BYTE => Some(("TrueType outlines", "fonts")),
            words::WORDS_BYTE => Some(("word layer", "words")),
            BASE64_BYTE => Some(("base64 runs", "base64")),
            ZSTD_AFTER_BYTE => Some(("zstd frame", "zstd")),
            _ if container_layer(d) => Some(("compressed containers", "containers")),
            _ => None,
        };
        if let Some((layer, feature)) = outer {
            // Not looked into (checked above as the decoders check what it wraps), but for the
            // features a container's header names and the word layer's core delta.
            name!(layer.into());
            if feature == "containers" {
                container_needs(features, d);
            } else {
                need(features, feature);
            }
            let words_inner = || read_varint(d.get(1..)?).ok().and_then(|(_, used)| d.get(1 + used..));
            if first == words::WORDS_BYTE
                && let Some(inner) = words_inner()
            {
                core_needs(inner, features, entries);
            }
            return Ok(());
        }
        if first == filter::FILTER_BYTE {
            let (choice, inner) = filter::split(&d[1..])?;
            let f = choice.filter;
            if names.is_some() {
                let table = match f & 15 {
                    filter::ARM64 => "ARM64 code",
                    filter::DEX_OFFSETS => "DEX references",
                    filter::CONTAINER_REMAPS => "DEX and class files in containers",
                    filter::ELF_RELA => "ELF relocations",
                    filter::PE_TABLES => "PE tables",
                    filter::MACHO_SIGNATURE => "Mach-O code signature",
                    filter::ELF_TABLES => "ELF tables",
                    filter::MACHO_TABLES => "Mach-O unwind tables",
                    filter::PE_UNWIND => "PE tables and unwind data",
                    _ if f == callsite::CALL_SITES => "call sites",
                    _ => "executable tables",
                };
                let go = if f & filter::GO_FUNCS != 0 { " with Go's function table" } else { "" };
                let arm = if f & filter::ARM64_CODE != 0 { " and ARM64 code" } else { "" };
                name!(alloc::format!("filter: {table}{go}{arm}"));
            }
            if f == filter::CONTAINER_REMAPS {
                need(features, "containers");
                need(features, "jvm");
                if let Some(container) = after_remaps(inner).filter(|c| container_layer(c)) {
                    container_needs(features, container);
                }
                return Ok(());
            }
            if f == filter::DEX_OFFSETS {
                need(features, "jvm");
            }
            d = filter_inner(f, inner)?;
            continue;
        }
        if matches!(first, raw::RAW_BYTE | raw::SEGMENTED_BYTE) {
            name!(if first == raw::RAW_BYTE { "level 0".into() } else { "level 0, segmented".into() });
            return Ok(());
        }
        let d = versioned(d)?;
        if first & 1 == 1 {
            name!("splice".into());
            return Ok(());
        }
        let (head, used) = read_varint(d)?;
        let (layout, _) = parse_header(head);
        if layout == LAYOUT_SEGMENTED {
            let (log, _) = read_varint(&d[used..])?;
            let segment = 1u64.checked_shl(u32::try_from(log).unwrap_or(64)).ok_or(Error::Corrupt)?;
            name!(match base_len {
                Some(n) => alloc::format!("segmented ({} segments of {} KiB)", core_len(n, d).ok().and_then(|l| u64::try_from(l).ok()).unwrap_or(0).div_ceil(segment), segment >> 10),
                None => alloc::format!("segmented ({} KiB segments)", segment >> 10),
            });
        } else {
            let layout = match layout {
                LAYOUT_INLINE => "inline",
                LAYOUT_SEPARATED => "separated",
                LAYOUT_FAST => "fast",
                _ => "",
            };
            name!(alloc::format!("{layout} layout"));
        }
        core_needs(d, features, entries);
        return Ok(());
    }
}

/// A container delta's own feature and those its scan's flags name ([`SCAN_NEEDS`]), xz also
/// for an xz stream its manifest names without the flag ([`container_flags`]).
fn container_needs(features: &mut Vec<&'static str>, container: &[u8]) {
    need(features, "containers");
    let flags = container_flags(container);
    for (flag, feature) in SCAN_NEEDS {
        if flags & flag != 0 {
            need(features, feature);
        }
    }
}

/// The features the core delta `delta` needs: `cm` where it codes literals by context mixing
/// ([`codec::declares_cm`]), a separated one by its header, a segmented one where one of its
/// segments does; with `entries`, its archive entries' ([`layer_chain`], not their own entries).
/// The segments are read as [`segment_parts`] reads them, to the end of the data: without the
/// lengths, which a delta after a history has no base for here.
fn core_needs(delta: &[u8], features: &mut Vec<&'static str>, entries: bool) {
    let next = |pos: &mut usize| -> Option<u64> {
        let (value, used) = read_varint(delta.get(*pos..)?).ok()?;
        *pos += used;
        Some(value)
    };
    let mut pos = 0;
    if delta.first().is_none_or(|&b| b & 3 != 0b10) {
        return;
    }
    let Some(head) = next(&mut pos) else { return };
    match parse_header(head).0 {
        LAYOUT_SEPARATED if codec::declares_cm(&delta[pos..]) => need(features, "cm"),
        LAYOUT_SEGMENTED if next(&mut pos).is_some() => {
            while pos < delta.len() {
                let (Some(_cursor), Some(word)) = (next(&mut pos), next(&mut pos)) else { break };
                let layout = if word & 3 == LAYOUT_SEGMENTED {
                    let (Some(_units), Some(layout)) = (next(&mut pos), next(&mut pos)) else { break };
                    layout
                } else {
                    word & 3
                };
                let Some(len) = usize::try_from(word >> 2).ok() else { break };
                let Some(body) = delta.get(pos..pos.saturating_add(len)) else { break };
                pos += len;
                if layout == LAYOUT_SEPARATED && codec::declares_cm(body) {
                    need(features, "cm");
                } else if layout == LAYOUT_SEGMENTED
                    && entries
                    && let Ok((_, used)) = read_varint(body)
                {
                    // An archive entry: its base slice's length, then its delta.
                    let _ = layer_chain(None, &body[used..], None, features, false);
                }
            }
        }
        _ => {}
    }
}

/// What a delta is made against: one earlier version (`&[u8]`, `Vec<u8>`, a byte string), or
/// a history of them (`&[Version]`: oldest first, each given whole or as the delta that rebuilds
/// it after those before it). Implemented for `[u8]`, `Vec<u8>` and `[u8; N]`, for `[Version]`,
/// `Vec<Version>` and `[Version; N]`, and for `&T`, `&mut T` and `Box<T>` of any of them; sealed:
/// no others.
pub trait Base: history::Sealed {
    /// What [`encode`] returns: the delta for one version; for a history a `Result`, as a delta
    /// in it may not decode.
    type Encoded;
    #[doc(hidden)]
    fn encode_after(&self, new: &[u8], options: Options, _: history::Token) -> Self::Encoded;
    #[doc(hidden)]
    #[allow(private_interfaces)]
    fn decode_after(&self, delta: &[u8], lim: Lim<'_>, _: history::Token) -> Result<Vec<u8>, Error>;
    #[doc(hidden)]
    #[allow(private_interfaces)]
    fn decode_reusing(&self, delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare, _: history::Token) -> Result<(), Error>;
    #[doc(hidden)]
    fn encode_reusing(&self, new: &[u8], options: Options, _: history::Token) -> Result<Vec<u8>, Error>;
}

impl Base for [u8] {
    type Encoded = Vec<u8>;
    fn encode_after(&self, new: &[u8], options: Options, _: history::Token) -> Vec<u8> {
        check::wrap(encode_one(self, new, options), new, options)
    }
    #[allow(private_interfaces)]
    fn decode_after(&self, delta: &[u8], lim: Lim<'_>, _: history::Token) -> Result<Vec<u8>, Error> {
        let (delta, check) = check::split(delta)?;
        let data = decode_one(self, delta, lim)?;
        check::verify(check, &data)?;
        Ok(data)
    }
    #[allow(private_interfaces)]
    fn decode_reusing(&self, delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare, _: history::Token) -> Result<(), Error> {
        let (delta, check) = check::split(delta)?;
        decode_one_into(self, delta, lim, out, spare)?;
        check::verify(check, &out.buf)
    }
    fn encode_reusing(&self, new: &[u8], options: Options, _: history::Token) -> Result<Vec<u8>, Error> {
        Ok(check::wrap(encode_one(self, new, options), new, options))
    }
}

impl Base for [Version<'_>] {
    type Encoded = Result<Vec<u8>, Error>;
    fn encode_after(&self, new: &[u8], options: Options, _: history::Token) -> Self::Encoded {
        history::encode(self, new, options).map(|delta| check::wrap(delta, new, options))
    }
    #[allow(private_interfaces)]
    fn decode_after(&self, delta: &[u8], lim: Lim<'_>, _: history::Token) -> Result<Vec<u8>, Error> {
        history::decode(self, delta, lim)
    }
    #[allow(private_interfaces)]
    fn decode_reusing(&self, delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare, _: history::Token) -> Result<(), Error> {
        history::decode_into(self, delta, lim, out, spare)
    }
    fn encode_reusing(&self, new: &[u8], options: Options, _: history::Token) -> Result<Vec<u8>, Error> {
        history::encode(self, new, options).map(|delta| check::wrap(delta, new, options))
    }
}

/// `Vec`s and arrays of bytes or versions, as their slices.
macro_rules! base_as_slice {
    ($([$($generics:tt)*] $owner:ty => $slice:ty),*) => {$(
        impl<$($generics)*> Base for $owner {
            type Encoded = <$slice as Base>::Encoded;
            fn encode_after(&self, new: &[u8], options: Options, _: history::Token) -> Self::Encoded {
                self[..].encode_after(new, options, history::Token(()))
            }
            #[allow(private_interfaces)]
    fn decode_after(&self, delta: &[u8], lim: Lim<'_>, _: history::Token) -> Result<Vec<u8>, Error> {
                self[..].decode_after(delta, lim, history::Token(()))
            }
            #[allow(private_interfaces)]
            fn decode_reusing(&self, delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare, _: history::Token) -> Result<(), Error> {
                self[..].decode_reusing(delta, lim, out, spare, history::Token(()))
            }
            fn encode_reusing(&self, new: &[u8], options: Options, _: history::Token) -> Result<Vec<u8>, Error> {
                self[..].encode_reusing(new, options, history::Token(()))
            }
        }
        impl<$($generics)*> history::Sealed for $owner {}
    )*};
}

base_as_slice! {
    [] Vec<u8> => [u8],
    [const N: usize] [u8; N] => [u8],
    ['a] Vec<Version<'a>> => [Version<'a>],
    ['a, const N: usize] [Version<'a>; N] => [Version<'a>]
}

/// Blanket delegations for references and boxed values so callers iterating over `&[&[u8]]` or
/// holding `Box<[u8]>` do not need `&**base`.
macro_rules! base_deref {
    ($([$($generics:tt)*] $wrapper:ty),*) => {$(
        impl<$($generics)*> Base for $wrapper {
            type Encoded = T::Encoded;
            fn encode_after(&self, new: &[u8], options: Options, token: history::Token) -> Self::Encoded {
                (**self).encode_after(new, options, token)
            }
            #[allow(private_interfaces)]
            fn decode_after(&self, delta: &[u8], lim: Lim<'_>, token: history::Token) -> Result<Vec<u8>, Error> {
                (**self).decode_after(delta, lim, token)
            }
            #[allow(private_interfaces)]
            fn decode_reusing(&self, delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare, token: history::Token) -> Result<(), Error> {
                (**self).decode_reusing(delta, lim, out, spare, token)
            }
            fn encode_reusing(&self, new: &[u8], options: Options, token: history::Token) -> Result<Vec<u8>, Error> {
                (**self).encode_reusing(new, options, token)
            }
        }
        impl<$($generics)*> history::Sealed for $wrapper {}
    )*};
}

base_deref! {
    [T: Base + ?Sized] &T,
    [T: Base + ?Sized] &mut T,
    [T: Base + ?Sized] Box<T>
}

/// Encodes `new` as a delta against `base` at the default level: one earlier version, or a
/// history of them (see [`Base`] and [`encode_with`]).
///
/// ```
/// let delta = ndelta::encode(b"hello", b"hello, world");
/// assert_eq!(ndelta::decode(b"hello", &delta).unwrap(), b"hello, world");
/// ```
#[must_use]
pub fn encode<B: Base + ?Sized>(base: &B, new: &[u8]) -> B::Encoded {
    base.encode_after(new, Options::default(), history::Token(()))
}

/// How many of the most recent earlier versions an encode after a history ([`encode_with`])
/// with `options` can use: older versions may be omitted without changing the delta, where the
/// versions kept are given whole ([`Version::Data`]). A caller that stores many versions can
/// read only these. By default every version given (`usize::MAX`), within
/// [`Options::history_bytes`]; with [`Options::history_window`] `Some(n)`, the last `n + 1`
/// (the version before and `n` earlier ones).
///
/// ```
/// use ndelta::{Options, Version};
/// let versions: Vec<Vec<u8>> = (0..30).map(|k| format!("version {k} of a file\n").repeat(40).into_bytes()).collect();
/// let history: Vec<Version> = versions.iter().map(|v| Version::Data(v)).collect();
/// let new = b"version 30 of a file\n".repeat(40);
/// let options = Options::default().history_window(Some(16));
/// assert_eq!(ndelta::history_window(options), 17);
/// let recent = &history[history.len().saturating_sub(ndelta::history_window(options))..];
/// assert_eq!(ndelta::encode_with(recent, &new, options), ndelta::encode_with(&history[..], &new, options));
/// assert_eq!(ndelta::history_window(Options::default()), usize::MAX);
/// ```
#[must_use]
pub const fn history_window(options: Options) -> usize {
    history::window(options)
}

/// Encodes `new` as a delta against `base` with the given options.
///
/// `base` is one earlier version, or a history: the earlier versions, oldest first, each
/// given whole ([`Version::Data`]) or as the delta that rebuilds it after those before it
/// ([`Version::Delta`]). After a history the delta may copy from earlier versions at any
/// distance, not only the one before: the other parent of a merge (list it before the parent the
/// merge was made on), or text an earlier version had that came back. The encoder considers the
/// versions given ([`Options::history_window`], [`Options::history_bytes`]: by default all,
/// within 1 GiB of earlier versions, nearest first; [`crate::history_window`]), rebuilds those given as
/// deltas, and where earlier ones hold parts of `new` that the version
/// before lacks, encodes `new` twice (against the version before, and against it with them) and
/// keeps the smaller delta; without such parts the delta is the one against the version before.
/// The delta records how far back it reaches; decode it after a history ending with the same
/// versions.
///
/// # Errors
///
/// For a history, as [`decode`] for the deltas in it.
#[must_use]
pub fn encode_with<B: Base + ?Sized>(base: &B, new: &[u8], options: Options) -> B::Encoded {
    base.encode_after(new, options, history::Token(()))
}


/// An encoder for many deltas, one after another: what an encode sets up (the models its
/// codings and parses price and code with, whose literal tables are reserved for all contexts,
/// 2.6 MB each, and the hash tables that index the base and the new data) stays with it for the
/// next, so a repacker, archiver or backup that encodes many small deltas does not allocate,
/// map and clear that memory each time. Deltas are those of [`encode_with`].
///
/// Keep one per thread (encodes take `&mut self`; `Encoder` is `Send` and `Sync`); with
/// [`Options::threads`] above 1 the work on other threads sets up its own memory, as plain
/// encodes do. It holds on to the memory of the largest encodes it did until it is dropped.
///
/// ```
/// let versions: [&[u8]; 3] = [b"one\n", b"one\ntwo\n", b"one\ntwo\nthree\n"];
/// let mut encoder = ndelta::Encoder::new();
/// let options = ndelta::Options::level(3);
/// let mut delta = Vec::new();
/// for w in versions.windows(2) {
///     encoder.encode_into(w[0], w[1], options, &mut delta).unwrap();
///     assert_eq!(delta, ndelta::encode_with(w[0], w[1], options));
/// }
/// // After a history, as `encode_with` (here the versions before the last one, whole).
/// let history = [ndelta::Version::Data(versions[0]), ndelta::Version::Data(versions[1])];
/// encoder.encode_into(&history, versions[2], options, &mut delta).unwrap();
/// assert_eq!(ndelta::decode(&history, &delta).unwrap(), versions[2]);
/// ```
#[derive(Default)]
pub struct Encoder {
    kept: encode::Kept,
}

/// Its name only: not the tables it keeps.
impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder").finish_non_exhaustive()
    }
}

impl Encoder {
    /// An encoder that has set up nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// [`encode_with`] into `out`: what it held is replaced by the delta, reusing `out`'s
    /// capacity where it is large enough.
    ///
    /// # Errors
    ///
    /// For a history, as [`encode_with`] (never for one base); `out` is then empty.
    pub fn encode_into<B: Base + ?Sized>(&mut self, base: &B, new: &[u8], options: Options, out: &mut Vec<u8>) -> Result<(), Error> {
        match encode::lending(&mut self.kept, || base.encode_reusing(new, options, history::Token(()))) {
            Ok(delta) => {
                if out.capacity() >= delta.len() {
                    out.clear();
                    #[allow(clippy::disallowed_methods)] // within its room, the delta made
                    out.extend_from_slice(&delta);
                } else {
                    *out = delta;
                }
                Ok(())
            }
            Err(e) => {
                out.clear();
                Err(e)
            }
        }
    }
}

/// [`encode_with`] with inputs it may change while it encodes: a filter that only rewrites
/// tables is applied to them in place rather than to copies (Chrome 155, 600 MB of input:
/// copies of both made most of the difference to the peak memory of a delta without the
/// filter). Both are as they were when this returns.
#[must_use]
pub fn encode_with_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Vec<u8> {
    let delta = encode_mut(base, new, options);
    check::wrap(delta, new, options)
}

/// Rebuilds the data a delta was made from, given the same `base`: the earlier version, or a
/// history ending with the versions the delta was made after (any of them given whole or as
/// deltas; versions before those it needs may be left out). Only the deltas needed are decoded.
/// Every delta made against one version also decodes after a history ending with it.
///
/// A few bytes of delta can describe gigabytes of output, as any compressed format can. For
/// deltas from untrusted sources use [`decode_with`] with [`DecodeOptions::max_output`] and
/// [`DecodeOptions::max_memory`].
///
/// # Errors
///
/// Returns [`Error::NeedsEarlier`] if the delta, or a delta it needs, reaches back further
/// than `base` does, or another error if the delta is malformed or does not belong to `base`.
pub fn decode<B: Base + ?Sized>(base: &B, delta: &[u8]) -> Result<Vec<u8>, Error> {
    base.decode_after(delta, Lim::none(usize::MAX), history::Token(()))
}

/// Like [`decode`], with decoder settings: the most output and memory to accept (for deltas from
/// untrusted sources: [`DecodeOptions::max_output`] and [`DecodeOptions::max_memory`]) and the
/// threads to use.
///
/// # Errors
///
/// Returns [`Error::TooLarge`] if an output would exceed the limit, or another error as
/// [`decode`] does.
pub fn decode_with<B: Base + ?Sized>(base: &B, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error> {
    options.run(|lim| base.decode_after(delta, lim, history::Token(())))
}

/// A decoder for many deltas, one after another: what a decode sets up (the models of
/// level 4-6 deltas, their literal tables reserved for megabytes, a history's rebuilt versions)
/// stays with it for the next, so a store that reads many small deltas does not allocate, map
/// and fill that memory each time. Results are those of [`decode_with`].
///
/// Keep one per thread (decodes take `&mut self`; `Decoder` is `Send` and `Sync`). It holds on
/// to the memory of the largest decodes it did until it is dropped.
///
/// ```
/// let versions: [&[u8]; 3] = [b"one\n", b"one\ntwo\n", b"one\ntwo\nthree\n"];
/// let deltas: Vec<Vec<u8>> = versions.windows(2).map(|w| ndelta::encode(w[0], w[1])).collect();
/// let mut decoder = ndelta::Decoder::new();
/// let mut out = Vec::new();
/// for (k, delta) in deltas.iter().enumerate() {
///     decoder.decode_into(versions[k], delta, ndelta::DecodeOptions::default(), &mut out).unwrap();
///     assert_eq!(out, versions[k + 1]);
/// }
/// // A history works the same way: here the last version from the deltas alone.
/// let mut history = vec![ndelta::Version::Data(versions[0])];
/// history.push(ndelta::Version::Delta(&deltas[0]));
/// decoder.decode_into(&history, &deltas[1], ndelta::DecodeOptions::default(), &mut out).unwrap();
/// assert_eq!(out, versions[2]);
/// ```
#[derive(Default)]
pub struct Decoder {
    spare: codec::Spare,
}

/// Its name only: not the tables and versions it keeps.
impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder that has set up nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// [`decode_with`] into `out`: what it held is replaced by the rebuilt data, in its memory
    /// where it is large enough (it grows only as needed).
    ///
    /// # Errors
    ///
    /// As [`decode_with`]; `out` is then empty.
    pub fn decode_into<B: Base + ?Sized>(&mut self, base: &B, delta: &[u8], options: DecodeOptions, out: &mut Vec<u8>) -> Result<(), Error> {
        let mut output = codec::Output::plain(core::mem::take(out));
        let done = options.run(|lim| base.decode_reusing(delta, lim, &mut output, &mut self.spare, history::Token(())));
        *out = output.buf;
        if done.is_err() {
            out.clear();
        }
        done
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Lengths times a share or a margin in 64 bits ([`times`]): in a 32-bit `usize` the
    /// encoder's decisions on data of tens of MB wrapped and took the wrong branch (a window's
    /// code of 86 MB times 50, a delta of 68 MB times 64; council round 13 sweep).
    #[test]
    fn lengths_times_shares_do_not_wrap() {
        let most = u32::MAX as usize;
        for (n, k) in [(86usize << 20, 50usize), (68 << 20, 64), (43 << 20, 100), (most, 100), (most / 64, 64)] {
            assert_eq!(times(n, k), n as u64 * k as u64);
            assert_eq!(n.checked_mul(k).is_none(), times(n, k) > usize::MAX as u64, "{n} {k}");
        }
        #[cfg(target_pointer_width = "32")]
        assert!((86usize << 20).checked_mul(50).is_none(), "the product wrapped");
    }

    /// A zstd frame after the base decodes, its size is read from it, and a cut frame or a
    /// frame for another base is refused or decodes to other data, never panics.
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_after_layer() {
        let base: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let mut new = base[1000..200_000].to_vec();
        new.extend((0..50_000u32).map(|i| (i % 251) as u8));
        new.extend_from_slice(&base[100..90_000]);
        let mut delta = vec![ZSTD_AFTER_BYTE];
        delta.extend(ndelta_zstd::compress_after(&base, &new, ZSTD_AFTER_LEVEL).unwrap());
        assert!(delta.len() < 60_000, "{}", delta.len());
        assert_eq!(decode(&base, &delta).unwrap(), new);
        assert_eq!(decoded_len(base.len(), &delta).unwrap(), new.len());
        for cut in [1, 5, delta.len() / 2, delta.len() - 1] {
            assert!(decode(&base, &delta[..cut]).is_err());
        }
        let _ = decode(&base[..10], &delta);
        assert!(decode_one(&base, &delta, Lim::none(new.len() - 1)).is_err());
    }

    /// The zstd frame after the base as asked, whatever the level: at level 1 with
    /// `zstd_after(true)` (kept, as at level 2, only where clearly smaller), not at level 2 with
    /// `zstd_after(false)` or past its limit.
    #[cfg(feature = "zstd")]
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn zstd_after_switch_wins_over_the_level() {
        let outlines = |seed: u64, n: usize| -> Vec<u8> {
            let mut x = seed;
            let mut out = vec![0, 1, 0, 0];
            while out.len() < n {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                // Points: small deltas, flags, now and then a longer value.
                out.extend_from_slice(&[(x & 7) as u8, ((x >> 8) & 3) as u8 + 1, if x >> 60 == 0 { (x >> 24) as u8 } else { (x >> 16 & 15) as u8 }]);
            }
            out
        };
        let (base, new) = (outlines(1, 120_000), outlines(2, 120_000));
        let framed = |options: Options| {
            let delta = encode_one(&base, &new, options.threads(1));
            assert_eq!(decode(&base, &delta).unwrap(), new);
            delta[0] == ZSTD_AFTER_BYTE
        };
        assert!(framed(Options::level(2)));
        assert!(!framed(Options::level(2).zstd_after(false)));
        assert!(!framed(Options::level(1)));
        assert!(framed(Options::level(1).zstd_after(true)));
        assert!(!framed(Options::level(2).limits(Limits::new().zstd_after_max(Some(1 << 17)))));
    }

    /// Signature hashing as asked: by size alone at levels that leave the hashes in the delta,
    /// never where turned off.
    #[test]
    fn codesign_switch_wins_over_the_level() {
        assert_eq!(Signed::price(2, None), None);
        assert_eq!(Signed::price(2, Some(true)), Some(0));
        assert_eq!(Signed::price(3, None), Some(encode::SLOWDOWN_PRICE as u64));
        assert_eq!(Signed::price(3, Some(true)), Some(encode::SLOWDOWN_PRICE as u64));
        assert_eq!(Signed::price(5, None), Some(0));
        assert_eq!(Signed::price(5, Some(false)), None);
    }

    /// Whether a segment of `layout` coded as `body` codes its literals by context mixing.
    #[cfg(feature = "cm")]
    fn context_mixed(layout: u64, body: &[u8]) -> bool {
        layout == LAYOUT_SEPARATED && codec::mixes_contexts(body)
    }

    /// Level 6 codes the literals of a moved and extended text by context mixing (within its
    /// cap, ten times the fastest candidate's decoding time), level 5 never: the decoder's
    /// context-mixing path stays covered by a delta the encoder writes.
    #[cfg(feature = "cm")]
    #[test]
    fn level_6_mixes_contexts() {
        let text = |seed: u64, lines: usize| -> Vec<u8> {
            let words = ["let", "value", "count", "fn", "return", "if", "else", "result", "name", "index", "{", "}", "=", ";"];
            let mut state = seed;
            let mut out = Vec::new();
            for _ in 0..lines {
                for _ in 0..6 {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    out.extend_from_slice(words[(state >> 40) as usize % words.len()].as_bytes());
                    out.push(b' ');
                }
                out.push(b'\n');
            }
            out
        };
        let base = text(1, 700);
        let mut new = base[6000..].to_vec();
        new.extend_from_slice(&base[..6000]);
        new.extend_from_slice(&text(2, 40));
        let is_mixed = |delta: &[u8]| {
            let (head, used) = read_varint(delta).unwrap();
            let (layout, body) = (parse_header(head).0, &delta[used..]);
            if layout == LAYOUT_SEGMENTED {
                segment_parts(base.len(), body, new.len()).unwrap().1.iter().any(|&(_, layout, body, _)| context_mixed(layout, body))
            } else {
                context_mixed(layout, body)
            }
        };
        for level in [5, 6] {
            let delta = encode_one(&base, &new, Options::level(level).threads(1));
            assert_eq!(is_mixed(&delta), level == 6, "level {level}");
            assert_eq!(decode(&base, &delta).unwrap(), new);
        }
        // `Options::cm(false)` turns context mixing off at level 6 (ENC-08).
        let no_cm = encode_one(&base, &new, Options::level(6).threads(1).cm(false));
        assert!(!is_mixed(&no_cm), "cm(false) must not emit context-mixed literals");
        assert_eq!(decode(&base, &no_cm).unwrap(), new);
    }

    /// A segmented delta of `new` against `base` in segments of `1 << log` bytes, its first
    /// `joined` segments coded as one entry, the others alone.
    fn grouped(base: &[u8], new: &[u8], log: u32, joined: usize) -> Vec<u8> {
        let cfg = Options::level(3).config();
        let shared = encode::Shared::build(base, Some(new), None, new.len(), cfg, 1);
        let segment = 1 << log;
        let mut out = Vec::new();
        coded_header(&mut out, base, new, LAYOUT_SEGMENTED);
        write_varint(&mut out, u64::from(log));
        let entry = |out: &mut Vec<u8>, start: usize, end: usize| {
            let (body, layout) = shared.encode_segment(&new[start..end], start, 0);
            write_varint(out, 0);
            if end - start > segment {
                write_varint(out, ((body.len() as u64) << 2) | LAYOUT_SEGMENTED);
                write_varint(out, (end - start).div_ceil(segment) as u64);
                write_varint(out, layout_code(layout));
            } else {
                write_varint(out, ((body.len() as u64) << 2) | layout_code(layout));
            }
            out.extend_from_slice(&body);
        };
        let mut start = (joined * segment).min(new.len());
        entry(&mut out, 0, start);
        while start < new.len() {
            let end = (start + segment).min(new.len());
            entry(&mut out, start, end);
            start = end;
        }
        out
    }

    /// The stream decoders refuse a delta rebuilding more than their limit, in each layout
    /// (raw, inline, segmented), and decode it at exactly its size.
    #[cfg(feature = "std")]
    #[test]
    fn stream_decode_limit() {
        let base: Vec<u8> = (0..300_000u32)
            .map(|i| i.wrapping_mul(2_654_435_761).to_be_bytes()[1])
            .collect();
        let mut new = base.clone();
        for i in (0..new.len()).step_by(997) {
            new[i] ^= 0x5a;
        }
        let segmented = grouped(&base, &new, 16, 1);
        for delta in [encode_one(&base, &new, Options::level(0)), encode(&base, &new), segmented] {
            let mut out = Vec::new();
            let err = decode_stream(&base, &delta[..], &mut out, DecodeOptions::default().max_output(new.len() - 1)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(out.len(), 0);
            decode_stream(&base, &delta[..], &mut out, DecodeOptions::default().max_output(new.len())).unwrap();
            assert_eq!(out, new);
            let mut copy = base.clone();
            let mut out = Vec::new();
            assert!(decode_stream_mut(&mut copy, &delta[..], &mut out, DecodeOptions::default().max_output(new.len() - 1)).is_err());
        }
    }

    #[test]
    fn joined_segment_entries_decode() {
        let base: Vec<u8> = (0..300_000u32)
            .map(|i| i.wrapping_mul(2_654_435_761).to_be_bytes()[1])
            .collect();
        let mut new = base.clone();
        for i in (0..new.len()).step_by(997) {
            new[i] ^= 0x5a;
        }
        for joined in [2, 3, 5] {
            let delta = grouped(&base, &new, 16, joined);
            assert_eq!(decode(&base, &delta).unwrap(), new, "{joined}");
            #[cfg(feature = "std")]
            {
                let mut out = Vec::new();
                decode_stream(&base, &delta[..], &mut out, DecodeOptions::default()).unwrap();
                assert_eq!(out, new, "{joined}");
            }
        }
        // A group claiming more segments than the new data has is corrupt.
        let mut bad = grouped(&base, &new, 16, 2);
        let short = grouped(&base, &new[..100_000], 16, 2);
        bad.truncate(short.len());
        assert!(decode(&base, &short).is_ok());
        assert!(decode(&base, &bad).is_err());
    }

    /// One `Decoder` decoding deltas of every level, layer and size in turn (and after a
    /// failed decode) rebuilds what the plain functions do: nothing an earlier decode left
    /// behind leaks into the next.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn decoder_reuses_exactly() {
        let mut state = 9u64;
        let mut rand = move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        let words = ["alpha ", "beta ", "gamma\n", "{\"key\": 1}, ", "delta ", "fn main() {}\n", "0x7f "];
        let mut text: Vec<u8> = (0..30_000).flat_map(|_| words[rand() % words.len()].bytes()).collect();
        let binary: Vec<u8> = (0..40_000).map(|_| (rand() % 7) as u8 * 37).collect();
        let mut versions = vec![text.clone()];
        for _ in 0..5 {
            for _ in 0..4 {
                let at = rand() % (text.len() - 100);
                text.splice(at..at + rand() % 50, words[rand() % words.len()].bytes());
            }
            versions.push(text.clone());
        }
        let mut cases: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
        for level in 0..=6 {
            for (base, new) in [(&versions[0], &versions[5]), (&versions[3], &versions[4]), (&binary, &versions[1])] {
                cases.push((base.clone(), encode_one(base, new, Options::level(level)), new.clone()));
            }
            let mut flipped = binary.clone();
            let at = rand() % flipped.len();
            flipped[at] ^= 1;
            cases.push((binary.clone(), encode_one(&binary, &flipped, Options::level(level)), flipped));
        }
        let mut decoder = Decoder::new();
        let mut out = Vec::new();
        let order: Vec<usize> = (0..cases.len()).chain((0..cases.len()).rev()).collect();
        for k in order {
            let (base, delta, new) = &cases[k];
            decoder.decode_into(&base[..], delta, DecodeOptions::default(), &mut out).unwrap();
            assert_eq!(out, *new, "case {k}");
            assert_eq!(decode(&base[..], delta).unwrap(), *new);
            // A failed or cut-short decode in between.
            assert!(decoder.decode_into(&base[..], &delta[..delta.len() / 2], DecodeOptions::default(), &mut out).is_err());
            assert_eq!(out, b"");
        }
        // Histories, given whole or as deltas.
        let mut chain = Chain::new(Options::default());
        let deltas: Vec<Vec<u8>> = versions.iter().map(|v| chain.push(v)).collect();
        for n in 1..deltas.len() {
            let history: Vec<Version> = deltas[..n].iter().map(|d| Version::Delta(d)).collect();
            decoder.decode_into(&history, &deltas[n], DecodeOptions::default(), &mut out).unwrap();
            assert_eq!(out, versions[n]);
            assert_eq!(decode(&history, &deltas[n]).unwrap(), versions[n]);
        }
        assert!(decoder.decode_into(&versions[0][..], &deltas[2], DecodeOptions::default().max_output(10), &mut out).is_err());
        assert_eq!(out, b"");
    }

    /// One `Encoder` encoding every level, one base and histories in turn (and a history that
    /// fails in between) makes the deltas the plain functions make.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn encoder_reuses_exactly() {
        let mut state = 5u64;
        let mut rand = move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        let words = ["alpha ", "beta ", "gamma\n", "{\"key\": 1}, ", "delta ", "fn main() {}\n", "0x7f "];
        let mut text: Vec<u8> = (0..20_000).flat_map(|_| words[rand() % words.len()].bytes()).collect();
        let binary: Vec<u8> = (0..30_000).map(|_| (rand() % 7) as u8 * 37).collect();
        let mut versions = vec![text.clone()];
        for _ in 0..4 {
            for _ in 0..4 {
                let at = rand() % (text.len() - 100);
                text.splice(at..at + rand() % 50, words[rand() % words.len()].bytes());
            }
            versions.push(text.clone());
        }
        // A history whose last version does not rebuild: its delta cut short.
        let cut = encode_one(&versions[0], &versions[1], Options::level(3));
        let broken = [Version::Data(&versions[0]), Version::Delta(&cut[..cut.len() / 2])];
        assert!(encode_with(&broken[..], &versions[2], Options::default()).is_err());
        let mut encoder = Encoder::new();
        let mut out = Vec::new();
        for level in (0..=6).chain((0..=6).rev()) {
            let options = Options::level(level).threads(1);
            for (base, new) in [(&versions[0], &versions[4]), (&versions[2], &versions[3]), (&binary, &versions[1])] {
                encoder.encode_into(&base[..], new, options, &mut out).unwrap();
                assert_eq!(out, encode_with(&base[..], new, options), "level {level}");
            }
            let history: Vec<Version> = versions[..3].iter().map(|v| Version::Data(v)).collect();
            encoder.encode_into(&history, &versions[3], options, &mut out).unwrap();
            assert_eq!(out, encode_with(&history, &versions[3], options).unwrap(), "level {level}");
            assert!(encoder.encode_into(&broken[..], &versions[2], options, &mut out).is_err());
            assert_eq!(out, b"");
        }
    }

    /// What a `_mut` function changes in place is put back when a panic unwinds through it.
    #[cfg(feature = "std")]
    #[test]
    fn in_place_changes_are_undone_on_panic() {
        let mut data = b"the caller's data".to_vec();
        let before = data.clone();
        let caught = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            for b in &mut data {
                *b ^= 0x55;
            }
            let changed = InPlace::new(&mut data, |d| d.iter_mut().for_each(|b| *b ^= 0x55));
            assert_ne!(changed[0], before[0]);
            panic!("in the middle of a decode");
        }));
        assert!(caught.is_err());
        assert_eq!(data, before);
    }

    /// What the CLI's `info` says of a delta: its layers, the features they need, the versions
    /// it reads.
    #[test]
    fn describe_names_layers_and_needs() {
        let base = b"one two three four five six seven eight nine ten\n".repeat(40);
        let mut new = base.clone();
        new.extend_from_slice(b"eleven twelve\n");
        let (layers, features, back) = describe(base.len(), &encode(&base[..], &new)).unwrap();
        assert!(layers.len() == 1 && layers[0].ends_with("layout") && features.is_empty() && back == 1, "{layers:?}");
        // After a history, reaching back to the first version.
        let v0 = b"alpha beta gamma delta epsilon zeta eta theta\n".repeat(60);
        let v1 = b"something else entirely, not like the first\n".repeat(60);
        let mut v2 = v0.clone();
        v2.extend_from_slice(b"iota\n");
        let history = [Version::Data(&v0), Version::Data(&v1)];
        let delta = encode(&history[..], &v2).unwrap();
        let (layers, _, back) = describe(v1.len(), &delta).unwrap();
        assert!(back == 2 && layers[0].starts_with("history"), "{layers:?} {back}");
        let (layers, ..) = describe(base.len(), &encode_with(&base[..], &new, Options::level(0))).unwrap();
        assert!(layers[0].starts_with("level 0") || layers[0] == "splice", "{layers:?}");
        assert_eq!(describe(0, &[0xf0, 1]), Err(Error::UnsupportedVersion));
    }

    /// `inspect_delta` and `describe_delta`: base-free header inspection across core, raw, splice,
    /// history, self-sized layers, segmented deltas, and malformed history inner headers.
    #[test]
    fn inspect_delta_and_describe_delta_cover_layers_and_malformed_histories() {
        let base = b"one two three four five six seven eight nine ten\n".repeat(40);
        let mut new = base.clone();
        new.extend_from_slice(b"eleven twelve\n");

        // Core delta: output_len is None without base_len.
        let core = encode(&base[..], &new);
        let info = inspect_delta(&core).unwrap();
        assert_eq!(info.output_len, None);
        assert_eq!(info.versions_needed, 1);
        assert!(!info.checked);

        // Raw level-0 delta: output_len is None without base_len.
        let raw_delta = encode_with(&base[..], &new, Options::level(0));
        assert_eq!(inspect_delta(&raw_delta).unwrap().output_len, None);

        // Checked splice delta: output_len is None, checked is true.
        let mut splice_new = base.clone();
        splice_new.push(b'!');
        let splice = encode_with(&base[..], &splice_new, Options::default().check(true));
        let info = inspect_delta(&splice).unwrap();
        assert_eq!(info.output_len, None);
        assert!(info.checked);

        // Truncated/corrupt history inner headers must fail identically in inspect, inspect_delta,
        // and describe_delta (plain and checked).
        for bad in [&[0x08u8, 0x02, 0x00, 0x00][..], &[0xb0, 0x08, 0x02, 0x00, 0x00, 0, 0, 0, 0]] {
            let expected = inspect(base.len(), bad).unwrap_err();
            assert_eq!(inspect_delta(bad), Err(expected), "inspect_delta on {bad:02x?}");
            assert_eq!(describe_delta(bad), Err(expected), "describe_delta on {bad:02x?}");
        }
        // History wrapping a truncated zstd frame: fails when `zstd` is enabled, or reports
        // `missing_feature = true` with `features: ["zstd"]` in reduced-feature builds.
        let hist_zstd: &[u8] = &[0x04, 0x90];
        #[cfg(feature = "zstd")]
        {
            let expected = inspect(base.len(), hist_zstd).unwrap_err();
            assert_eq!(inspect_delta(hist_zstd), Err(expected));
            assert_eq!(describe_delta(hist_zstd), Err(expected));
        }
        #[cfg(not(feature = "zstd"))]
        {
            let expected = inspect(base.len(), hist_zstd).unwrap();
            assert_eq!(inspect_delta(hist_zstd).unwrap(), expected);
            let (info, _, missing) = describe_delta(hist_zstd).unwrap();
            assert_eq!(info, expected);
            assert!(info.features.contains(&"zstd"));
            assert!(missing);
        }

        // Self-sized base64 layer reports Some(output_len) even without base_len.
        #[cfg(feature = "base64")]
        {
            const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut b1 = Vec::new();
            let mut b2 = Vec::new();
            for i in 0..8192usize {
                let c = B64[(i * 7 + 3) % 64];
                b1.push(c);
                b2.push(if i == 100 { B64[(i * 7 + 4) % 64] } else { c });
            }
            let d = encode_with(&b1, &b2, Options::level(3).base64(true));
            let info = inspect_delta(&d).unwrap();
            if info.features.contains(&"base64") {
                assert_eq!(info.output_len, Some(b2.len()));
            }
        }

        // Segmented delta reports KiB segment size cleanly without base_len.
        #[cfg(feature = "std")]
        {
            let big_base = b"0123456789abcdef\n".repeat(12_000);
            let mut big_new = big_base.clone();
            big_new[100_000] = b'X';
            let mut seg = Vec::new();
            let lim = Limits::new().stream_segment_log(16); // 64 KiB segments
            encode_stream(&big_base, &big_new[..], big_new.len() as u64, &mut seg, Options::level(3).limits(lim)).unwrap();
            let (info, layers, missing) = describe_delta(&seg).unwrap();
            assert_eq!(info.output_len, None);
            assert!(!missing);
            assert!(layers.iter().any(|l| l == "segmented (64 KiB segments)"), "{layers:?}");
        }
    }

    /// Public value/state trait bounds, `Options::new()`, `LimitError: core::error::Error`,
    /// `Version` equality, `Base` blanket impls (`&T`, `&mut T`, `Box<T>`), and
    /// `Encoder::encode_into` capacity reuse.
    #[test]
    fn public_api_traits_and_delegations() {
        const DEFAULT_OPTIONS: Options = Options::new();
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        fn assert_error<T: core::error::Error>() {}
        assert_eq!(DEFAULT_OPTIONS, Options::default());

        assert_send::<Error>();
        assert_sync::<Error>();
        assert_error::<Error>();
        assert_send::<LimitError>();
        assert_sync::<LimitError>();
        assert_error::<LimitError>();
        assert_send::<Limit>();
        assert_sync::<Limit>();
        assert_send::<Limits>();
        assert_sync::<Limits>();
        assert_send::<Options>();
        assert_sync::<Options>();
        assert_send::<DecodeOptions>();
        assert_sync::<DecodeOptions>();
        assert_send::<Version<'_>>();
        assert_sync::<Version<'_>>();
        assert_send::<Encoder>();
        assert_send::<Decoder>();
        assert_send::<Chain>();

        // `Version` implements `PartialEq, Eq`.
        assert_eq!(Version::Data(b"abc"), Version::Data(b"abc"));
        assert_ne!(Version::Data(b"abc"), Version::Delta(b"abc"));

        // `Base` blanket impls for `&T`, `&mut T`, and `Box<T>`.
        let bases: Vec<&[u8]> = vec![b"hello world", b"goodbye world"];
        let new = b"hello, brave new world!";
        for base in &bases {
            let delta = encode(base, new);
            assert_eq!(decode(base, &delta).unwrap(), new);
        }
        let mut slice: &[u8] = b"hello world";
        let mut_ref = &mut slice;
        let delta_mut = encode(&mut_ref, new);
        assert_eq!(decode(&mut_ref, &delta_mut).unwrap(), new);
        let boxed: Box<[u8]> = b"hello world".to_vec().into_boxed_slice();
        let delta_box = encode(&boxed, new);
        assert_eq!(decode(&boxed, &delta_box).unwrap(), new);
        let hist: Box<[Version<'_>]> = vec![Version::Data(b"one"), Version::Data(b"two")].into_boxed_slice();
        let delta_hist = encode(&hist, b"one two").unwrap();
        assert_eq!(decode(&hist, &delta_hist).unwrap(), b"one two");

        // `Encoder::encode_into` reuses `out`'s existing capacity when large enough.
        let mut enc = Encoder::new();
        let mut out = Vec::with_capacity(4096);
        let ptr_before = out.as_ptr();
        let cap_before = out.capacity();
        enc.encode_into(b"hello world", new, Options::new(), &mut out).unwrap();
        assert_eq!(out.as_ptr(), ptr_before);
        assert_eq!(out.capacity(), cap_before);
        assert_eq!(decode(b"hello world", &out).unwrap(), new);
    }
}

#[cfg(test)]
mod options_equality_tests {
    use super::*;

    /// The packed default caps are the levels' own.
    #[test]
    fn level_caps_are_the_configs() {
        for level in 0..=Options::MAX_LEVEL {
            let options = Options::level(level);
            assert_eq!(encode::level_slowdown_cap(options.own_level()), options.config().slowdown_cap(), "level {level}");
        }
    }
}
