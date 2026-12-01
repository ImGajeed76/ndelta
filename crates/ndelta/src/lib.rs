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
pub use stream::{
    decode_stream, decode_stream_mut, encode_stream,
};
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

use core::fmt;

/// Reasons a delta can fail to decode. More may come in later releases.
///
/// The decoder finds that a delta does not fit, not always why: a delta decoded against the
/// wrong base may read past its end ([`Error::Truncated`]) or find values out of range
/// ([`Error::Corrupt`]), and one that only splices the base can decode to wrong data, unless
/// it carries a check value of its output ([`Options::check`]), which finds the rest
/// ([`Error::Mismatch`]).
///
/// Every entry point names a refused delta with the same error, with two allowances (FORMAT.md,
/// "Errors"): on 32-bit targets a count past the address space is [`Error::Corrupt`] where 64-bit
/// targets read on to [`Error::Truncated`]; and a delta declaring more output than can be held
/// that is damaged as well may be [`Error::TooLarge`] to [`decode`] and [`Decoder`] (which hold
/// the whole output) and corrupt or truncated to the stream decoders (which meet the damage first).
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

/// Whether a delta is a core one (no layer): its first byte starts the header, a splice's
/// (lowest bit set) or a coded delta's (lowest bits `10`). Layers and the history have first
/// bytes with the lowest two bits clear.
pub(crate) const fn is_core(first: u8) -> bool {
    first & 1 == 1 || first & 3 == 2
}

/// `inner`, the delta a layer that wraps core deltas only wraps (an ordinary filter, filter 10,
/// the word layer, filter 14's rows), if it is a core delta: none at all is a delta cut short
/// (truncated: its first byte is read past the end), another first byte the grammar's (corrupt).
pub(crate) fn core_inner(inner: &[u8]) -> Result<&[u8], Error> {
    match inner.first() {
        Some(&b) if is_core(b) => Ok(inner),
        Some(_) => Err(Error::Corrupt),
        None => Err(Error::Truncated),
    }
}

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

/// The delta, if it is a core one. A checked delta here (inside a layer, or inside a checked
/// delta) is corrupt: only a whole delta may carry a check value.
pub(crate) fn versioned(delta: &[u8]) -> Result<&[u8], Error> {
    let &first = delta.first().ok_or(Error::Truncated)?;
    if first == check::CHECK_BYTE {
        return Err(Error::Corrupt);
    }
    if !is_core(first) {
        return Err(Error::UnsupportedVersion);
    }
    Ok(delta)
}

pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(value as u8);
}

/// A varint (FORMAT.md, "Varints"): data ending inside one is truncated; one of more than 10
/// bytes, past 64 bits (a 10th byte above 1) or not minimal (a last byte of 0 after others),
/// corrupt. Out of line: it is called in many places, and inlined everywhere it took kilobytes
/// of the decoder (level 0's operations loops read short ones inline).
#[inline(never)]
pub(crate) fn read_varint(data: &[u8]) -> Result<(u64, usize), Error> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return if (i > 0 && byte == 0) || (i == 9 && byte > 1) { Err(Error::Corrupt) } else { Ok((value, i + 1)) };
        }
    }
    Err(if data.len() < 10 { Error::Truncated } else { Error::Corrupt })
}

/// Low bits of a coded delta's header.
const CODED: u64 = 0b10;

/// Splice kinds, the two bits after a splice's first (set) bit: a region replaced at a prefix;
/// an insertion or removal at a prefix; at the end; at the start.
const SPLICE_REPLACE: u64 = 0;
const SPLICE_AT: u64 = 1;
const SPLICE_AT_END: u64 = 2;
const SPLICE_AT_START: u64 = 3;
/// Exp-Golomb parameter of a splice's removed count (less one): on 1,582 single-region edits of
/// git histories (rails, rust-analyzer, tokio) headers took 4.29 / 4.25 / 4.20 bytes with 0 / 1 / 2.
const SPLICE_REMOVED_K: u32 = 2;

/// Bits written least significant first.
struct Bits {
    out: Vec<u8>,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: u64, count: u32) {
        for k in 0..count {
            if self.used.is_multiple_of(8) {
                self.out.push(0);
            }
            #[allow(clippy::cast_possible_truncation)]
            let bit = ((value >> k) & 1) as u8;
            *self.out.last_mut().expect("pushed") |= bit << (self.used % 8);
            self.used += 1;
        }
    }

    /// Exp-Golomb code of `value` with parameter `k`.
    fn exp_golomb(&mut self, value: u64, k: u32) {
        let q = (value >> k) + 1;
        let n = q.ilog2();
        self.put(0, n);
        self.put(1, 1);
        self.put(q, n);
        self.put(value, k);
    }
}

/// Reads bits least significant first.
struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
}

impl BitReader<'_> {
    fn get(&mut self, count: u32) -> Result<u64, Error> {
        let mut value = 0;
        for k in 0..count {
            let byte = self.data.get(self.at / 8).ok_or(Error::Truncated)?;
            value |= u64::from(byte >> (self.at % 8) & 1) << k;
            self.at += 1;
        }
        Ok(value)
    }

    fn exp_golomb(&mut self, k: u32) -> Result<u64, Error> {
        let mut n = 0;
        while self.get(1)? == 0 {
            n += 1;
            if n > 62 {
                return Err(Error::Corrupt);
            }
        }
        let q = (1u64 << n) | self.get(n)?;
        // A value past 64 bits is corrupt (it wrapped: a count of 0).
        let high = (q - 1).checked_mul(1 << k).ok_or(Error::Corrupt)?;
        Ok(high | self.get(k)?)
    }

    /// Bytes read, the last one partly.
    fn bytes(&self) -> usize {
        self.at.div_ceil(8)
    }
}

/// Bits that hold any position in data of `len` bytes (0 to `len`).
fn position_bits(len: usize) -> u32 {
    usize::BITS - len.leading_zeros()
}

/// A splice's prefix, removed count and header length (after the version byte), from its header
/// bits: the first bit set, the kind, for kinds but a replacement whether it removes (else it
/// inserts), the prefix in `position_bits(base_len)` bits where the kind has one, the removed
/// count less one (Exp-Golomb) where something is removed, the inserted count (Exp-Golomb)
/// where something may be inserted; then padding to the byte and the inserted bytes, which
/// must end the delta (so a cut delta is refused, not decoded short).
fn splice_header(base_len: usize, delta: &[u8]) -> Result<(usize, usize, usize, usize), Error> {
    let mut bits = BitReader { data: delta, at: 1 };
    let kind = bits.get(2)?;
    let cuts = kind == SPLICE_REPLACE || bits.get(1)? == 1;
    trace!("splice", kind << 1 | u64::from(cuts));
    let prefix = if matches!(kind, SPLICE_REPLACE | SPLICE_AT) {
        usize::try_from(bits.get(position_bits(base_len))?).map_err(|_| Error::Corrupt)?
    } else {
        0
    };
    let removed = if cuts {
        usize::try_from(bits.exp_golomb(SPLICE_REMOVED_K)?)
            .ok()
            .and_then(|r| r.checked_add(1))
            .ok_or(Error::Corrupt)?
    } else {
        0
    };
    let prefix = match kind {
        SPLICE_AT_END => base_len.checked_sub(removed).ok_or(Error::Corrupt)?,
        _ => prefix,
    };
    prefix.checked_add(removed).filter(|&end| end <= base_len).ok_or(Error::Corrupt)?;
    let inserted = if kind == SPLICE_REPLACE || !cuts {
        usize::try_from(bits.exp_golomb(SPLICE_REMOVED_K)?).map_err(|_| Error::Corrupt)?
    } else {
        0
    };
    // The padding bits after the header are 0, and the kind is the one the counts call for
    // (FORMAT.md, "Header").
    let padded = bits.at.is_multiple_of(8) || delta[bits.at / 8] >> (bits.at % 8) == 0;
    let stays = base_len - prefix - removed;
    let kind_ok = match kind {
        SPLICE_REPLACE => inserted > 0,
        SPLICE_AT_END => true,
        _ => stays > 0 && (cuts || inserted > 0) && (kind == SPLICE_AT_START || prefix > 0),
    };
    if !(padded && kind_ok) {
        return Err(Error::Corrupt);
    }
    Ok((prefix, removed, bits.bytes(), inserted))
}

/// Inserted bytes up to this length are always sent as a splice without trying the coder: on
/// the text sample and deltabench text pairs the coder never beat the splice there.
const SPLICE_ALWAYS: usize = 8;

/// A coded delta this much larger than the changed region falls back to a plain splice.
const STORED_MARGIN: usize = 16;
/// Above this length a splice is not even considered.
const SPLICE_MAX: usize = 4096;

/// Bases at least this large are first indexed only around the edits.
const LAZY_INDEX_MIN_BASE: usize = 64 << 10;

/// A delta this small from the near index is kept: indexing the rest of the base could save
/// at most these few bytes.
const LAZY_INDEX_ACCEPT: usize = 64;

/// Edits inserting more than this skip the near index: changelogs that prepend 100 KB of
/// new text parsed twice for nothing, while moves of a few KB still often code as nearby
/// copies.
const LAZY_INDEX_MAX_INSERTED: usize = 32 << 10;

/// Layouts of a coded delta.
const LAYOUT_INLINE: u64 = 0;
const LAYOUT_SEPARATED: u64 = 1;
const LAYOUT_SEGMENTED: u64 = 2;
const LAYOUT_FAST: u64 = 3;

/// Segments of a large delta cover at least `1 << MIN_SEGMENT_LOG` bytes of new data each:
/// small enough to keep all threads busy from 4 MiB up, and each segment picks its own
/// layout, which suits files that mix code, data and text.
const MIN_SEGMENT_LOG: u32 = 21;

/// Text is coded as one stream instead of segments when that is smaller by `1/JOIN_MARGIN`.
const JOIN_MARGIN: usize = 100;

/// The same for binary data, whose parse is slower and gains from more threads.
const MIN_BINARY_SEGMENT_LOG: u32 = 20;

fn size_diff(base: &[u8], new: &[u8]) -> u64 {
    size_diff_of(base.len() as u64, new.len() as u64)
}

fn size_diff_of(base_len: u64, new_len: u64) -> u64 {
    let diff = i128::from(new_len) - i128::from(base_len);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let zigzag = ((diff << 1) ^ (diff >> 127)) as u64;
    zigzag
}

/// Header of a coded delta: size difference, a two-bit layout and the low bits `10`.
fn coded_header(out: &mut Vec<u8>, base: &[u8], new: &[u8], layout: u64) {
    write_varint(out, (size_diff(base, new) << 4) | (layout << 2) | CODED);
}

/// Header of a segmented delta of `new_len` bytes against a base of `base_len`.
#[cfg(feature = "std")]
fn segmented_header(out: &mut Vec<u8>, base_len: u64, new_len: u64) {
    write_varint(
        out,
        (size_diff_of(base_len, new_len) << 4) | (LAYOUT_SEGMENTED << 2) | CODED,
    );
}

/// Layout and size difference from a coded delta's header value.
const fn parse_header(head: u64) -> (u64, u64) {
    ((head >> 2) & 3, head >> 4)
}

/// Threads decoding `segments` segments, of which the first `read` take about `work`
/// nanoseconds of one core to decode ([`segment_work`]): as many as [`DecodeOptions::threads`]
/// asked for, else one per [`THREAD_WORK`] of the work all are likely to take, at most one per segment
/// and per core (`NDT_DTHREADS` sets the count, research). Each thread costs CPU time: its own
/// output buffers and maps (page faults) and cold caches.
#[inline(never)]
pub(crate) fn decode_threads(segments: usize, (read, work): (usize, u64)) -> usize {
    // Decoding comes out the same on any number of threads.
    if !sync::THREADS {
        return 1;
    }
    let threads = match asked_threads() {
        0 => {
            let likely = work.saturating_mul(segments as u64) / read.max(1) as u64;
            usize::try_from(likely.div_ceil(tune::get("TWORK", THREAD_WORK) as u64))
                .unwrap_or(usize::MAX)
                .min(decode_thread_cap(segments))
        }
        asked => asked.min(segments),
    };
    tune::get("DTHREADS", threads).max(1)
}

/// The most threads decoding `segments` segments may use: as many as [`DecodeOptions::threads`]
/// asked for, else one per core, at most one per segment.
pub(crate) fn decode_thread_cap(segments: usize) -> usize {
    match asked_threads() {
        0 => threads_available(),
        asked => asked,
    }
    .min(segments)
    .max(1)
}

/// Whether segments of binary data `new` would decode on one thread anyway, so that coding it as
/// one stream gives up no decoding thread: its decoding work is at most one thread's
/// ([`THREAD_WORK`], what [`decode_threads`] gives a thread at least), counting what its rebuilt
/// bytes cost at the least ([`segment_work`]'s per-byte rate of the separated layout, in which
/// levels 4-6 code binary data and executables: 0.204 ns a byte, so up to about 39 MB). A
/// property of the data and the decoder, not of how many jobs the encoder plans (core round 36;
/// before, at most [`SEGMENTS_PER_THREAD`] of the plan's segments, which with 8 jobs cut a 13.5 MB
/// font into 13 segments, 3.5% larger and through the font layer 6x slower to decode).
/// Research: `NDT_ONEWORK=0` counts the plan's segments as before.
pub(crate) fn decodes_on_one_thread(new: &[u8], segment: usize) -> bool {
    if tune::get("ONEWORK", 1) == 0 {
        return new.len().div_ceil(segment.max(1)) <= SEGMENTS_PER_THREAD;
    }
    SEPARATED_WORK.saturating_mul(new.len() as u64) / 1000 <= THREAD_WORK as u64
}

/// The work a decoding thread is given at least, in nanoseconds of one core: about three times
/// what a thread costs (its first segment faults in its own output buffer and model tables,
/// about 900 pages: 2.5 ms of CPU, 2026-11-05), so that a thread adds at most about a third
/// to the CPU time of the work it takes over and usually far less. Executables: level 3
/// (approximate copies, a segment a thread) on 8 cores, wall time 0.67 of one thread per 8
/// segments, CPU +8%; level 2 0.90, +9%; level 1 0.77, +27% (median per file, simulated from
/// per-segment times); text and fonts of a few MB mostly stay on one thread.
pub(crate) const THREAD_WORK: usize = 8_000_000;

/// About how long one core takes to decode a segment of `len` bytes coded as `body` in
/// `layout`, in nanoseconds: by bytes rebuilt and bytes of coded body, whose costs differ by how
/// the body is coded.
pub(crate) fn segment_work(layout: u64, body: &[u8], len: usize) -> u64 {
    let (per_byte, per_coded) = match layout {
        // The approximate form codes its literals apart (rANS, decoded before the operations):
        // they cost little next to the operations' bytes and the bytes they copy. Research:
        // `NDT_LITWORK=0` charges them as before.
        LAYOUT_FAST => match fast::approx_literals(body).filter(|_| tune::get("LITWORK", 1) == 1) {
            Some((literals, coded)) if literals <= len && coded <= body.len() => {
                let copied = (len - literals) as u64;
                return (FAST_WORK * copied + FAST_CODED_WORK * (body.len() - coded) as u64 + FAST_LITERAL_WORK * literals as u64) / 1000;
            }
            _ => (FAST_WORK, FAST_CODED_WORK),
        },
        LAYOUT_SEPARATED => match read_varint(body)
            .ok()
            .and_then(|(head, _)| codec::LiteralMode::from_bits(head & ((1 << codec::MODE_BITS) - 1)).ok())
        {
            Some(mode) if mode.approximates() => (APPROX_WORK, APPROX_CODED_WORK),
            Some(mode) if mode.inline() => (INLINE_WORK, INLINE_CODED_WORK),
            _ => (SEPARATED_WORK, SEPARATED_CODED_WORK),
        },
        _ => (INLINE_WORK, INLINE_CODED_WORK),
    };
    (per_byte * len as u64 + per_coded * body.len() as u64) / 1000
}

/// About how long one core takes to decode a segment of `len` bytes coded as `body` in `layout`
/// (nanoseconds, the start of a decode apart: [`decode_time`]), for the encoder's choices
/// ([`delta_work`]): fitted to whole decodes, with costs per segment and per table the header
/// fits, the fast layout's literals coded with the base's words, and the separated layout's
/// literals apart from its operations. [`segment_work`] stays what decoding threads are counted
/// from. Research: `NDT_SEGTIME=0` takes [`segment_work`].
pub(crate) fn segment_time(layout: u64, body: &[u8], len: usize) -> u64 {
    if tune::get("SEGTIME", 1) == 0 {
        return segment_work(layout, body, len);
    }
    let len64 = len as u64;
    match layout {
        LAYOUT_FAST => match fast::form(body) {
            Some(fast::Form::Plain { words, fitted }) => {
                let [per_byte, per_coded, word_tables, per_table, segment] = FAST_TIME;
                (per_byte * len64 + per_coded * body.len() as u64 + word_tables * u64::from(words) + per_table * fitted as u64 + segment) / 1000
            }
            Some(fast::Form::Second) => {
                let [per_byte, per_coded, segment] = FAST2_TIME;
                (per_byte * len64 + per_coded * body.len() as u64 + segment) / 1000
            }
            _ => segment_work(layout, body, len),
        },
        LAYOUT_SEPARATED => match read_varint(body).ok().and_then(|(head, used)| Some((codec::LiteralMode::from_bits(head & ((1 << codec::MODE_BITS) - 1)).ok()?, head >> codec::MODE_BITS, used))) {
            // The literals (their count leads the body) are coded apart, in blocks stored or
            // rANS coded: the rest of the body, the operations, costs the most a byte (taken as
            // the body less a byte a literal: compressed data's literals take about that).
            Some((codec::LiteralMode::Diffs, literals, _)) => {
                let [per_byte, per_op, per_literal, segment] = DIFF_TIME;
                let literals = usize::try_from(literals).unwrap_or(usize::MAX).min(len);
                let ops = body.len().saturating_sub(literals) as u64;
                (per_byte * len64 + per_op * ops + per_literal * literals as u64 + segment) / 1000
            }
            Some((mode, literals, used)) if !mode.approximates() && !mode.inline() => {
                let [per_byte, per_op, per_coded, per_block, segment] = SEPARATED_TIME;
                let literals = usize::try_from(literals).unwrap_or(usize::MAX).min(len);
                let ops = body.len().saturating_sub(literals) as u64;
                let coded = rans::coded_symbols(body, used, literals);
                let blocks = coded.div_ceil(rans::BLOCK) as u64;
                (per_byte * len64 + per_op * ops + per_coded * coded as u64 + per_block * blocks + segment) / 1000
            }
            _ => segment_work(layout, body, len),
        },
        _ => segment_work(layout, body, len),
    }
}

/// [`segment_time`]'s costs in thousandths of a nanosecond, fitted to one-thread decoding cycles
/// of single-segment deltas (the start apart), each kind weighted alike, out of fold by file (LOG
/// 2026-11-07 "segment time"): 1,319 fast-layout deltas of text (fair12-14 tuning sets), SVG
/// images, notebooks and PDFs: per byte rebuilt, per byte coded, once where literals take the
/// base's words (their tables' set-up), per fitted table, per segment; mean |log| error of the
/// whole decode 0.72 -> 0.23 (SVG images predicted 2.7x, deltas of 1 MB or more 15.8x, notebooks
/// 0.64x; now 0.76-1.02 per kind).
const FAST_TIME: [u64; 5] = [3, 14_328, 29_649_438, 11_447_636, 19_598_526];
/// The fast layout's second form: per byte rebuilt, per byte coded, per segment (its tables'
/// fitting): 227 deltas, mean |log| 0.36 -> 0.25.
const FAST2_TIME: [u64; 3] = [114, 9_270, 198_010_151];
/// The separated layout with plain literals: per byte rebuilt, per byte of operations (the body
/// less a byte a literal), per literal in rANS blocks ([`rans::coded_symbols`]), per such block
/// (its table), per segment: 420 deltas of text and of office documents, PDFs and jars without
/// the container layer; mean |log| 0.80 -> 0.19 (office documents and PDFs predicted 1.5-3.8x,
/// text 0.31-0.36x; with all literals at one cost, 0.26, a PNG image's mostly rANS-coded
/// literals 0.45x: LOG 2026-11-07 "rANS literals").
const SEPARATED_TIME: [u64; 5] = [13, 67_721, 3_563, 46_689_838, 18_528_415];
/// With difference literals: per byte rebuilt, per byte of operations, per literal, per segment:
/// 68 deltas, mean |log| 0.66 -> 0.20.
const DIFF_TIME: [u64; 4] = [88, 84_733, 138, 14_273_316];

/// [`segment_work`]'s costs in thousandths of a nanosecond per byte rebuilt and per byte coded,
/// fitted to 3,183 segments' decode times on one core (2026-11-05: executables at levels 1-3,
/// text and fonts of 1-22 MB at levels 1-3; median predicted/measured 0.98-1.01 per kind, p10
/// 0.22-0.79, p90 1.41-3.34).
const FAST_WORK: u64 = 769;
const FAST_CODED_WORK: u64 = 11_210;
const INLINE_WORK: u64 = 113;
const INLINE_CODED_WORK: u64 = 69_870;
const SEPARATED_WORK: u64 = 204;
const SEPARATED_CODED_WORK: u64 = 3_860;
const APPROX_WORK: u64 = 3_305;
const APPROX_CODED_WORK: u64 = 75_400;
/// A literal of the fast layout's approximate form (binary data), whose literals are coded
/// apart: fitted with the other costs kept to one-thread decoding cycles of 519 such deltas of
/// every binary kind (round 19's tuning decodes, each kind weighted alike; LOG 2026-11-07
/// "literals apart"): about 2 cycles. Charged as copies and coded bytes before, mostly-literal
/// deltas (PNG images, PDFs and office files without the container layer) were predicted at
/// 14-23x their decoding time (mean |log| error 2.4-3.1), now 0.1-0.6; executables 0.21 -> 0.22.
const FAST_LITERAL_WORK: u64 = 444;
/// About how long one core takes to decode `delta`, a delta of `new_len` bytes against a
/// `base_len`-byte base without its version byte, in nanoseconds ([`segment_time`] of its
/// segments, through a table filter, and the kernel's work for its output); a layer it does
/// not model (containers, transforms) is taken to decode as fast as the fast layout, so that a
/// slower decode is not taken for one whose time is not known (a Go program's container delta at level 3 decoded at 3.2 cycles a
/// byte: prometheus 3.13.4 -> 3.15.0, Mach-O ARM64).
pub(crate) fn delta_work(delta: &[u8], base_len: usize, new_len: usize) -> u64 {
    kernel_work(new_len) + layout_work(delta, base_len, new_len)
}

/// The kernel's work for `new_len` bytes of output, nanoseconds ([`encode::KERNEL_FRESH_COST`],
/// all of it in fresh memory, at 4.5 cycles a nanosecond). Research: `NDT_KWORK` (picoseconds a byte; 0: none).
fn kernel_work(new_len: usize) -> u64 {
    let per_byte = tune::get("KWORK", encode::KERNEL_FRESH_COST * 1000 * 2 / 9 / 16) as u64;
    per_byte * new_len as u64 / 1000
}

/// [`delta_work`] without the kernel's.
fn layout_work(delta: &[u8], base_len: usize, new_len: usize) -> u64 {
    let unknown = FAST_WORK * new_len as u64 / 1000;
    let delta = match delta.split_first() {
        Some((&filter::FILTER_BYTE, rest)) => match filter::split(rest) {
            Ok((choice, inner)) if filter::in_place(choice.filter) => inner,
            Ok((choice, inner)) if choice.filter == callsite::CALL_SITES => match callsite::split(inner) {
                Ok((_, inner)) => return layout_work(inner, base_len, new_len),
                Err(_) => return unknown,
            },
            _ => return unknown,
        },
        _ => delta,
    };
    let Some((head, used)) = delta.first().filter(|&&b| b & 3 == 2).and_then(|_| read_varint(delta).ok()) else {
        return unknown;
    };
    let (layout, body) = (parse_header(head).0, &delta[used..]);
    if layout != LAYOUT_SEGMENTED {
        return segment_time(layout, body, new_len);
    }
    segment_parts(base_len, body, new_len).map_or(unknown, |(segment, parts)| {
        parts.iter().map(|&(_, layout, body, units)| segment_time(layout, body, units.saturating_mul(segment))).sum()
    })
}

/// Threads a decoding step that splits its work by core may use: as many as
/// [`DecodeOptions::threads`] asked for, else one per core.
pub(crate) fn decode_cores() -> usize {
    match asked_threads() {
        0 => threads_available(),
        asked => asked,
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    // The decode threads asked for ([`DecodeOptions::threads`]) by the decode this thread runs
    // or works for ([`ThreadsScope`]); 0: by the work.
    // With them, in the high 32 bits, the memory for more threads rebuilding an xz stream in MiB
    // ([`DecodeOptions::xz_memory`]; all ones: any): one value, which the threads a decode starts
    // copy as they did the threads alone.
    static DECODE_THREADS: core::cell::Cell<u64> = const { core::cell::Cell::new(ASKED_DEFAULT) };
    // The decoded bytes a stream decoder holds ahead of its writing, as the decode this thread
    // runs asked ([`DecodeOptions::stream_ahead`]): read on that thread only.
    static DECODE_AHEAD_ASKED: core::cell::Cell<usize> = const { core::cell::Cell::new(DECODE_AHEAD) };
}

/// [`asked`] where nothing was asked: threads by the work, 1 GiB for xz threads.
const ASKED_DEFAULT: u64 = (XZ_MEMORY_MIB as u64) << 32;

/// [`limits::XZ_MEMORY`] in MiB.
#[allow(clippy::cast_possible_truncation)] // 1024
const XZ_MEMORY_MIB: u32 = (limits::XZ_MEMORY >> 20) as u32;

/// The decode threads and xz memory the decode this thread runs or works for asked for, as one
/// value (`DECODE_THREADS`): the threads in the low 32 bits (0: by the work).
#[cfg_attr(not(feature = "std"), allow(clippy::missing_const_for_fn))]
pub(crate) fn asked() -> u64 {
    #[cfg(feature = "std")]
    return DECODE_THREADS.get();
    #[cfg(not(feature = "std"))]
    ASKED_DEFAULT
}

/// The memory for more threads rebuilding an xz stream that decode asked for, bytes
/// (`usize::MAX`: any).
#[cfg_attr(not(feature = "containers"), allow(dead_code))]
pub(crate) fn asked_xz_memory() -> usize {
    let mib = asked() >> 32;
    if mib == u64::from(u32::MAX) { usize::MAX } else { usize::try_from(mib << 20).unwrap_or(usize::MAX) }
}

/// The decoded bytes a stream decoder may hold ahead of its writing, as the decode this thread
/// runs asked.
#[cfg(feature = "std")]
pub(crate) fn asked_ahead() -> usize {
    DECODE_AHEAD_ASKED.get()
}

/// Decoded segments a stream decoder holds ahead of its writing, beyond one a thread: about this
/// many bytes, at least a segment ([`DecodeOptions::stream_ahead`]). Two segments a thread (as
/// before) held most of the output of large deltas, whose segments are large: a 600 MB tar
/// (32 MiB segments, 8 threads) 550 MiB; a 19 GB pair about 16 GiB (32 threads).
const DECODE_AHEAD: usize = 64 << 20;

/// The decode threads asked for by the decode this thread runs or works for (0: by the work).
#[allow(clippy::cast_possible_truncation)] // the low 32 bits
pub(crate) fn asked_threads() -> usize {
    asked() as u32 as usize
}

/// While it lives, this thread's decodes use the threads `threads` asks for
/// ([`DecodeOptions::threads`]); a decode sets it, and the threads it starts set it to the same.
pub(crate) struct ThreadsScope(#[cfg_attr(not(feature = "std"), allow(dead_code))] u64);

impl ThreadsScope {
    /// For `asked` as [`asked`] gives it.
    pub(crate) fn new(asked: u64) -> Self {
        #[cfg(feature = "std")]
        return Self(DECODE_THREADS.replace(asked));
        #[cfg(not(feature = "std"))]
        Self(asked)
    }
}

/// `DECODE_AHEAD_ASKED` as it was, set back when dropped.
#[cfg(feature = "std")]
struct AheadScope(usize);

#[cfg(feature = "std")]
impl Drop for AheadScope {
    fn drop(&mut self) {
        DECODE_AHEAD_ASKED.set(self.0);
    }
}

impl Drop for ThreadsScope {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        DECODE_THREADS.set(self.0);
    }
}

/// Decoder settings: the most output to accept and the threads to use. The default accepts any
/// size and picks the threads by the work.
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
    /// in place, filter 10's remapped copy, the word layer's rewritten base, the call-site rows,
    /// a history's versions joined or rebuilt, base64's expanded base, a font's transformed one:
    /// its copy and chunk index, and three
    /// times its streams' plain text, a stream stopped past a third of what is left), its inner
    /// delta output and the streams it rebuilds (three times the room the new data leaves them:
    /// one at a time, each stopped once past it), the tables and windows of the xz and zstd compressors it runs
    /// again (their level is the delta's), each copy or transform of the base a layer makes (a
    /// filter's copy, base64's runs expanded, a font's tables, the words layer's dictionary and
    /// rewritten base as they are made, the call-site rows, the base before a
    /// zstd frame), the tables layers make from the output (the unwind filters' and call-site
    /// tables, the span of a table a stream decoder restores, the pieces of a level-0 delta it
    /// writes), the literals a segment holds apart from its copies, a layer's inner output, an
    /// archive entry's output, a history's versions. A
    /// step that needs more than `bytes` beside what the layers outside it hold fails with
    /// [`Error::TooLarge`], on any number of threads alike; one that fits waits for other
    /// threads to give memory back, so the output and the errors are those of one thread. With
    /// a limit, a container scans its base and rebuilds its streams on one thread and archive
    /// entries holding memory decode one at a time (the work inside each still on all threads).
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

/// The encoder's measure of how many segments decode on one thread: up to it, coding them as one
/// stream is taken to give up no decoding thread. True of fast-layout segments; [`decode_threads`]
/// gives slower ones (approximate copies) a thread each.
pub(crate) const SEGMENTS_PER_THREAD: usize = 8;

/// Encodes a single replaced region: everything outside it is unchanged. Bit-packed header
/// ([`splice_header`]); 1,582 single-region edits of git histories: 4.20 header bytes each, 5.15
/// with varint fields.
fn splice(base: &[u8], new: &[u8], prefix: usize, suffix: usize) -> Vec<u8> {
    let removed = base.len() - prefix - suffix;
    let inserted = &new[prefix..new.len() - suffix];
    let mut bits = Bits { out: Vec::with_capacity(inserted.len() + 16), used: 0 };
    bits.put(1, 1);
    if removed > 0 && !inserted.is_empty() {
        bits.put(SPLICE_REPLACE, 2);
        bits.put(prefix as u64, position_bits(base.len()));
    } else {
        let kind = if suffix == 0 {
            SPLICE_AT_END
        } else if prefix == 0 {
            SPLICE_AT_START
        } else {
            SPLICE_AT
        };
        bits.put(kind, 2);
        bits.put(u64::from(removed > 0), 1);
        if kind == SPLICE_AT {
            bits.put(prefix as u64, position_bits(base.len()));
        }
    }
    if removed > 0 {
        bits.exp_golomb(removed as u64 - 1, SPLICE_REMOVED_K);
    }
    if removed == 0 || !inserted.is_empty() {
        bits.exp_golomb(inserted.len() as u64, SPLICE_REMOVED_K);
    }
    let mut out = bits.out;
    out.extend_from_slice(inserted);
    out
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
    /// entries, about a quarter of the bytes in the corpora's archives) are rebuilt from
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
        let depth = if depth == 0 { 1 } else if depth > 16 { 16 } else { depth };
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
    pub const fn max_slowdown(self, percent: Option<u16>) -> Self {
        let cap = match percent {
            Some(p) if p < 100 => 100,
            Some(p) => p,
            None => 0,
        };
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
    /// computed again by the decoder (filter 8), where that saves bytes: SHA-256 over the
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

/// Level 2's charge on a container delta of `len` bytes decoding `extra` nanoseconds more slowly
/// than the plain delta (`plain_time`, [`decode_time`]) at the level's price
/// ([`container_price`]): what its slower decoding costs ([`slowdown_charge`]), for streams
/// and containers that cannot pay before they are coded ([`container::encode`]).
#[cfg(feature = "containers")]
pub(crate) fn rebuild_charge(len: usize, extra: u64, plain_time: u64) -> usize {
    container_price(2).map_or(0, |price| slowdown_charge(len, plain_time.saturating_add(extra), plain_time, price))
}

/// The modelled start of a decode, nanoseconds: the process and the container's
/// ([`encode::START_COST`], cycles at 4.5 a nanosecond as [`segment_work`]).
fn decode_start() -> u64 {
    encode::start_cost() / encode::COST_SCALE * 2 / 9
}

/// A delta's modelled decoding time from its work ([`delta_work`]): the start included.
fn decode_time(work: u64) -> u64 {
    decode_start() + work
}

/// The price levels 2 and 3 put on a container delta's slower decoding against the delta
/// without the layer, on modelled decoding times (the inner delta's, the kernel's for the
/// output and the layer's own work fitted, `container::DECODE_WORK`). Level 2: price 1, the
/// container kept where its size times its decoding time is the smaller (user's level decision,
/// 2026-11-01). Level 3: none, the smaller delta kept, as milestone 15 did and as levels 4-6 do
/// (user's decision 2026-11-10: never bigger beats a faster decode). With price 20, milestone 16
/// coded 54 of 154 tuning images and 39 of 66 PDFs at level 3 more than 25% larger than
/// milestone 15; kept wherever smaller they decode as milestone 15's did (0.7-0.9x its one-thread
/// first call), 6.6-15x milestone 16's in images, spreadsheets and PDFs. Research: `NDT_CPRICE`
/// (level 3's price, milestone 16's [`encode::SLOWDOWN_PRICE`]), `NDT_CPRICE2` (level 2; 0: the
/// smaller).
pub(crate) fn container_price(level: u8) -> Option<usize> {
    let price = match level {
        2 => tune::get("CPRICE2", LEVEL2_CONTAINER_PRICE),
        3 => tune::get("CPRICE", 0),
        _ => 0,
    };
    (price > 0).then_some(price)
}

/// See [`container_price`].
const LEVEL2_CONTAINER_PRICE: usize = 1;

/// The size [`container_price`]'s `price` charges a delta of `len` bytes decoding in `time`
/// against one decoding in `other` (both [`decode_time`]s): it is kept where its size and the
/// charge beat the other's, `len (1 + (s - 1) / price)` for a slowdown `s` (as the level's
/// other choices weigh time).
fn slowdown_charge(len: usize, time: u64, other: u64, price: usize) -> usize {
    let charge = len as u128 * u128::from(time.saturating_sub(other)) / (price as u128 * u128::from(other.max(1)));
    usize::try_from(charge).unwrap_or(usize::MAX)
}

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

/// [`decoded_len`] of a delta without a check value: a layer's inner delta, which never has one.
pub(crate) fn inner_len(base_len: usize, mut delta: &[u8]) -> Result<usize, Error> {
    // A loop over the layers that wrap another delta (filters 8 and 14, the history layer), each
    // inner delta checked as its decoder checks it ([`layers::check_inner`]).
    loop {
        if delta.first() == Some(&font::FONT_BYTE) {
            #[cfg(feature = "fonts")]
            return font::decoded_len(delta);
            #[cfg(not(feature = "fonts"))]
            return Err(Error::MissingFeature("fonts"));
        }
        if delta.first() == Some(&words::WORDS_BYTE) {
            #[cfg(feature = "words")]
            {
                // Its inner delta is a core delta, as its decoder requires.
                core_inner(words::inner(delta)?)?;
                return words::decoded_len(base_len, delta);
            }
            #[cfg(not(feature = "words"))]
            return Err(Error::MissingFeature("words"));
        }
        if delta.first() == Some(&BASE64_BYTE) {
            #[cfg(feature = "base64")]
            return base64::decoded_len(delta);
            #[cfg(not(feature = "base64"))]
            return Err(Error::MissingFeature("base64"));
        }
        if delta.first() == Some(&ZSTD_AFTER_BYTE) {
            #[cfg(feature = "zstd")]
            return ndelta_zstd::after_size(&delta[1..])
                .map_err(zstd_error)
                // Past the address space (32-bit targets): too large here.
                .and_then(|len| usize::try_from(len).map_err(|_| Error::TooLarge));
            #[cfg(not(feature = "zstd"))]
            return Err(Error::MissingFeature("zstd"));
        }
        if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
            let (choice, inner) = filter::split(rest)?;
            match choice.filter {
                filter::CONTAINER_REMAPS => {
                    #[cfg(feature = "containers")]
                    return container::decoded_len(container::split_remaps(inner)?.1);
                    #[cfg(not(feature = "containers"))]
                    return Err(Error::MissingFeature("containers"));
                }
                filter::MACHO_SIGNATURE | callsite::CALL_SITES => delta = filter_inner(choice.filter, inner)?,
                f => return core_len(base_len, versioned(filter_inner(f, inner)?)?),
            }
            continue;
        }
        if history::is_layer(delta) {
            let (back, inner) = history::refs(delta)?;
            match back[..] {
                [1] => delta = inner,
                _ => return Err(Error::NeedsEarlier(*back.last().unwrap_or(&1))),
            }
            continue;
        }
        if matches!(delta.first(), Some(&(raw::RAW_BYTE | raw::SEGMENTED_BYTE))) {
            return raw::decoded_len(base_len, delta);
        }
        #[cfg(feature = "containers")]
        if container::is_layer(delta) {
            return container::decoded_len(delta);
        }
        #[cfg(not(feature = "containers"))]
        if container_layer(delta) {
            return Err(Error::MissingFeature("containers"));
        }
        return core_len(base_len, versioned(delta)?);
    }
}

/// Room for `len` elements whose count a delta declares (review 2, finding 5: a few bytes may
/// declare any length): reserved without a panic or an abort where the memory cannot be had, as
/// [`Error::TooLarge`]. Nothing is touched: where the memory is written, bound the count by what
/// the delta has produced instead.
#[cfg_attr(not(feature = "base64"), allow(dead_code))]
pub(crate) fn room<T>(len: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::TooLarge)?;
    Ok(v)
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

/// The delta a filter's delta `inner` (after its filter number `filter`, not 5) wraps, checked as
/// its decoder checks it: filters 8 and 14 any delta the layer grammar allows
/// ([`layers::check_inner`]), the others (after filter 10's maps) a core delta.
fn filter_inner(filter: u64, inner: &[u8]) -> Result<&[u8], Error> {
    let inner = match filter {
        filter::MACHO_SIGNATURE => return Ok(signed_inner(inner)?.1),
        callsite::CALL_SITES => return Ok(call_sites_inner(inner)?.1),
        filter::DEX_OFFSETS => {
            let (len, used) = read_varint(inner)?;
            let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
            inner.get(used.saturating_add(len)..).ok_or(Error::Truncated)?
        }
        _ => inner,
    };
    core_inner(inner)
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
    fn need(features: &mut Vec<&'static str>, f: &'static str) {
        if !features.contains(&f) {
            features.push(f);
        }
    }
    let (mut layers, mut features, mut back) = (Vec::new(), Vec::<&'static str>::new(), 1);
    let (mut d, check) = check::split(delta)?;
    if check.is_some() {
        layers.push("check value".into());
    }
    // What the decoders refuse of layers inside layers is refused, below a history layer too
    // (without the base), and what decoded_len refuses of the headers, unless a history layer
    // makes the base another (its versions are not known); a missing feature is listed instead.
    layers::check_delta(d, true)?;
    match inner_len(base_len, d) {
        Err(Error::MissingFeature(f)) => need(&mut features, f),
        Err(e) if !history::is_layer(d) => return Err(e),
        _ => {}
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
        if let Some((name, feature)) = outer {
            // Not looked into (checked above as the decoders check what it wraps).
            layers.push(name.into());
            need(&mut features, feature);
            break;
        }
        if first == filter::FILTER_BYTE {
            let (choice, inner) = filter::split(&d[1..])?;
            let f = choice.filter;
            let name = match f & 15 {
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
            layers.push(alloc::format!("filter: {name}{go}{arm}"));
            if f == filter::CONTAINER_REMAPS {
                need(&mut features, "containers");
                need(&mut features, "jvm");
                break;
            }
            if f == filter::DEX_OFFSETS {
                need(&mut features, "jvm");
            }
            d = filter_inner(f, inner)?;
            continue;
        }
        if history::is_layer(d) {
            let (refs, inner) = history::refs(d)?;
            back = back.max(refs.iter().copied().max().unwrap_or(1));
            let refs: Vec<String> = refs.iter().map(|r| alloc::format!("{r}")).collect();
            layers.push(alloc::format!("history (versions {} back)", refs.join(", ")));
            // A reference alone: the new data is that version itself.
            if inner.is_empty() {
                break;
            }
            d = inner;
            continue;
        }
        if matches!(first, raw::RAW_BYTE | raw::SEGMENTED_BYTE) {
            layers.push(if first == raw::RAW_BYTE { "level 0".into() } else { "level 0, segmented".into() });
            break;
        }
        let d = versioned(d)?;
        if first & 1 == 1 {
            layers.push("splice".into());
            break;
        }
        let (head, used) = read_varint(d)?;
        let (layout, _) = parse_header(head);
        let name = match layout {
            LAYOUT_INLINE => "inline",
            LAYOUT_SEPARATED => "separated",
            LAYOUT_FAST => "fast",
            _ => "",
        };
        if layout == LAYOUT_SEGMENTED {
            let (log, _) = read_varint(&d[used..])?;
            let segment = 1u64.checked_shl(u32::try_from(log).unwrap_or(64)).ok_or(Error::Corrupt)?;
            let len = core_len(base_len, d).ok().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
            layers.push(alloc::format!("segmented ({} segments of {} KiB)", len.div_ceil(segment), segment >> 10));
        } else {
            layers.push(alloc::format!("{name} layout"));
        }
        break;
    }
    Ok((layers, features, back))
}

/// [`decoded_len`] of a core delta.
pub(crate) fn core_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    if delta.first().is_some_and(|&b| b & 1 == 1) {
        let (_, removed, _, inserted) = splice_header(base_len, delta)?;
        return (base_len - removed).checked_add(inserted).ok_or(Error::Corrupt);
    }
    let (head, _) = read_varint(delta)?;
    len_after(base_len, parse_header(head).1)
}

/// The length of the data a delta rebuilds from `base_len` bytes, where it says its size
/// difference is `zigzag` ([`size_diff_of`]).
pub(crate) fn len_after(base_len: usize, zigzag: u64) -> Result<usize, Error> {
    let diff = i128::from(zigzag >> 1) ^ -i128::from(zigzag & 1);
    let len = i128::try_from(base_len).map_err(|_| Error::Corrupt)? + diff;
    if len < 0 {
        return Err(Error::Corrupt);
    }
    // Beyond the address space (32-bit targets): too large here.
    usize::try_from(len).map_err(|_| Error::TooLarge)
}

/// What a delta is made against: one earlier version (`&[u8]`, `Vec<u8>`, a byte string), or
/// a history of them (`&[Version]`: oldest first, each given whole or as the delta that rebuilds
/// it after those before it). Implemented for those types only.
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
/// Keep one per thread (encodes take `&mut self`; `Encoder` is `Send`, not `Sync`); with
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
#[derive(Debug, Default)]
pub struct Encoder {
    kept: encode::Kept,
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

/// First byte of a delta of the base64 layer (decoders without the `base64` feature refuse it).
const BASE64_BYTE: u8 = 0x70;

/// First byte of a delta that is one zstd frame of the new data compressed after the base
/// (its matches reach into the base, as `zstd --patch-from` writes; see [`zstd_after`]).
const ZSTD_AFTER_BYTE: u8 = 0x90;

/// Whether `delta` starts with a container layer (version 3; versions 1 and 2, `0x10` and
/// `0x30`, are retired and refused as unsupported), for decoders built without the
/// `containers` feature, and [`describe`].
fn container_layer(delta: &[u8]) -> bool {
    delta.first() == Some(&0x40)
}

/// The data of a delta of a layer that transforms its inputs (fonts, base64), if it is one.
/// A `0x90` layer's frame refused: too large as such, corrupt otherwise (a frame cut short
/// is corrupt as well: the layer's frame is the rest of the delta).
#[cfg(feature = "zstd")]
fn zstd_error(e: ndelta_zstd::Error) -> Error {
    if e == ndelta_zstd::Error::TooLarge { Error::TooLarge } else { Error::Corrupt }
}

fn decode_transform_layer(base: &[u8], delta: &[u8], lim: Lim<'_>, spare: &mut codec::Spare) -> Option<Result<Vec<u8>, Error>> {
    trace!("tag", tag_of(delta));
    let _ = (base, lim, &spare);
    match *delta.first()? {
        #[cfg(feature = "fonts")]
        font::FONT_BYTE => Some(font::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "fonts"))]
        font::FONT_BYTE => Some(Err(Error::MissingFeature("fonts"))),
        #[cfg(feature = "base64")]
        BASE64_BYTE => Some(base64::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "base64"))]
        BASE64_BYTE => Some(Err(Error::MissingFeature("base64"))),
        #[cfg(feature = "zstd")]
        ZSTD_AFTER_BYTE => Some(decode_zstd_after(base, &delta[1..], lim)),
        #[cfg(not(feature = "zstd"))]
        ZSTD_AFTER_BYTE => Some(Err(Error::MissingFeature("zstd"))),
        #[cfg(feature = "words")]
        words::WORDS_BYTE => Some(words::decode(base, delta, lim, spare)),
        #[cfg(not(feature = "words"))]
        words::WORDS_BYTE => Some(Err(Error::MissingFeature("words"))),
        _ => None,
    }
}

/// The content of a `0x90` layer's zstd frame, rebuilt after the base: the frame decodes after
/// a copy of the base, then the content is split off it (both held while it decodes).
#[cfg(feature = "zstd")]
fn decode_zstd_after(base: &[u8], frame: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let len = ndelta_zstd::after_size(frame).map_err(zstd_error)?;
    let len = usize::try_from(len).map_err(|_| Error::TooLarge)?;
    lim.output(len)?;
    let _held = lim.take(base.len().saturating_add(len))?;
    ndelta_zstd::decode_after(base, frame, lim.out).map_err(zstd_error)
}

/// The delta through the font layer, if `new` is a TrueType font and that is smaller.
#[cfg(feature = "fonts")]
fn with_fonts(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    // From level 3: the transform costs decoding time (about 70 MB/s each way).
    if !Options::layer(options.switch(SW_FONTS), options.tuned().level >= 3) {
        return None;
    }
    if !font::may_be_font(new) {
        return None;
    }
    let inner = options.fonts(false);
    // Both deltas at once: a font is one or two segments, so either alone leaves most threads
    // idle (Cascadia Code VTT sources, 1.1-1.6 MB: level 3 took 0.15-0.66 s, hdiffz 0.04-0.16).
    // Where the font does not transform, the plain delta is the one the caller would code.
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => font::encode(base, new, inner),
        _ => Some(encode_one(base, new, inner)),
    });
    let plain = both.pop().flatten()?;
    let Some(layered) = both.pop().flatten() else {
        return Some(plain);
    };
    // The layer rebuilds the whole font (about 4 ns per font byte), so below level 6 it is
    // kept, like one stream over segments, only where smaller by `1/JOIN_MARGIN`: near-ties
    // stay plain.
    let margin = if options.tuned().level < 6 {
        plain.len().checked_div(tune::get("FONTTIE", JOIN_MARGIN)).unwrap_or(0)
    } else {
        0
    };
    // Kept wherever smaller, as the containers are at level 3 (user's decision 2026-11-10: never
    // bigger beats a faster decode). The transforms take 5-33 cycles per byte of glyph data, so a
    // light edit of a 16 MB CJK font, 427 bytes through the layer, decodes in about 700 M cycles,
    // 667 bytes plain in 64 M; the level's 1.25x cap had made 19 of 82 tuning font pairs at level
    // 3 more than 25% bigger than at milestone 15 (worst 4.1x). Research: `NDT_FONTCAP=1` weighs
    // the layer within the level's cap (`Config::capped`) as before.
    let fast = tune::get("FONTCAP", 0) == 0
        || options.tuned().config().capped(8, true, font::delta_work(base, new, &layered), delta_work(&plain, base.len(), new.len()));
    Some(if layered.len() + margin < plain.len() && fast { layered } else { plain })
}

/// The base64 layer's delta, if `new` has enough base64 text and the layer makes the delta
/// smaller than the one without it.
#[cfg(feature = "base64")]
fn with_base64(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    if !Options::layer(options.switch(SW_BASE64), options.tuned().level >= 2) {
        return None;
    }
    let runs = base64::plan(base, new, options.lim().get(limits::at::BASE64_SHARE))?;
    let inner = options.base64(false);
    // Both deltas at once, as for fonts (notebooks took 3.25x the time with the layer).
    let level = options.tuned().level;
    let mut both = parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => base64::encode_planned(base, new, &runs, inner),
        _ => encode_one(base, new, inner),
    });
    let plain = both.pop()?;
    let layered = both.pop()?;
    Some(if layered.len() < plain.len() { layered } else { plain })
}

/// The stream encoder's delta of an archive [`Limits::archive_stream_from`] or larger (the
/// group codes the changed entry against its counterpart alone, where the whole-input parse
/// thins its index over all the others; smaller archives are not measured; `NDT_ARCHSTREAM`
/// sets the size) with a changed
/// entry it codes as a group, else `None`. Groups' own encodes (`big_streams`) never stream.
#[cfg(feature = "std")]
fn as_stream(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    let from = tune::get("ARCHSTREAM", options.lim().get(limits::at::ARCHIVE_STREAM_FROM));
    if new.len() < from.max(options.lim().min_streamed()) || options.big_streams || !stream::plans_groups(base, new, options) {
        return None;
    }
    let mut out = Vec::new();
    stream::encode_stream_in_memory(base, new, &mut out, options).ok()?;
    Some(out)
}

/// The delta of `new` against one earlier version.
pub(crate) fn encode_one(base: &[u8], new: &[u8], options: Options) -> Vec<u8> {
    let _phase = phases::enter("encode", 0);
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    #[cfg(feature = "std")]
    if let Some(delta) = as_stream(base, new, options) {
        return delta;
    }
    if let Some(signed) = Signed::of(base, new, options)
        && let Some(delta) = signed.encode(&mut new.to_vec(), options, |new| encode_inner(base, new, options.codesign(false)))
    {
        return delta;
    }
    encode_inner(base, new, options).0
}

/// [`encode_one`] after the code signature filter: with the call-site layer where it is smaller
/// ([`with_call_sites`]), with its modelled decoding time where known ([`Timed`]).
fn encode_inner(base: &[u8], new: &[u8], options: Options) -> Timed {
    let Some((below, options)) = level_below_own(options, new) else { return encode_inner_at(base, new, options) };
    let sides = [options, below];
    let deltas = parallel(2, options.job_threads(new.len(), &[options.level, below.level]), |k| encode_inner_at(base, new, sides[k]));
    own_or_below(deltas, (base.len(), options))
}

/// How level 6 weighs level 5's own delta ([`level_below_own`]): the flags of
/// [`Options::weighed`].
struct Weigh;

impl Weigh {
    /// A side of the weighing.
    const SIDE: u8 = 1;
    /// Level 6's own side codes only its own body and the default level's (the anchor of its
    /// cap, as in its chain), level 5's delta holding the other lower levels'.
    const OWN_ONLY: u8 = 2;
    /// Level 6's own body is level 5's parse in level 6's coding: no parse of its own.
    const NO_OWN_PARSE: u8 = 4;
    /// Research (`NDT_L6L5=2`): its own side without the default level's body.
    const NO_DEFAULT: u8 = 8;
}

/// The options of level 5 and of level 6 for weighing level 6's own delta against level 5's own
/// (the one `-5` writes) once, at the top (design decision 7 = B), if this encode does: level 6 of
/// text. Level 6's chain coded level 5 only as a fallback body in its own literal contexts, and
/// its layers chose in two stages, so level 5's own delta was never a candidate: level 6 was
/// larger than level 5 on 9 of 382 frontier pairs (consolidation C1). Its own side then codes
/// level 5's parse in its own coding, with the default level's body as the cap's anchor: level
/// 6's own parse won on few files for a third of its encode (core round 43). Binary data keeps
/// its chain (weighing it gained nothing: fonts encoded 1.15x, images 1.48x). Research (knobs):
/// `NDT_L6L5` 0 never weighs; 1 weighs beside level 6's whole chain; 2 its own body only; 3 as 2
/// with the default level's body; 4 the rule above (the default); `NDT_L6OWN=1` keeps level 6's
/// own parse.
fn level_below_own(options: Options, new: &[u8]) -> Option<(Options, Options)> {
    if options.tuned().level != Options::MAX_LEVEL || options.fallback || options.text || options.weighed != 0 {
        return None;
    }
    let (mode, own_parse) = match tune::get("L6L5", 4) {
        4 if encode::looks_textual(new) => (3, tune::get("L6OWN", 0) == 1),
        4 | 0 => return None,
        mode => (mode, tune::get("L6OWN", 1) == 1),
    };
    let flags = Weigh::SIDE | if mode >= 2 { Weigh::OWN_ONLY } else { 0 } | if own_parse { 0 } else { Weigh::NO_OWN_PARSE };
    let flags = flags | if mode == 2 { Weigh::NO_DEFAULT } else { 0 };
    let below = Options { level: 5, order2: false, zstd_high: false, word_parts: true, weighed: Weigh::SIDE, ..options.with_switch(SW_XZ_HIGH, options.xz_high_at(5)) };
    Some((below, Options { weighed: flags, ..options }))
}

/// Of level 6's own delta and level 5's own ([`level_below_own`]), the one level 6 keeps: where
/// both times are modelled, within its cap the smaller ([`encode::Config::chosen_body`]), level
/// 5's on ties; else the smaller.
fn own_or_below(deltas: Vec<Timed>, (base_len, options): (usize, Options)) -> Timed {
    let times: Option<Vec<(usize, u64)>> = deltas.iter().map(|(d, t)| t.map(|t| (d.len(), t))).collect();
    let chosen = times.as_ref().and_then(|times| options.tuned().config().chosen_body(times, base_len));
    #[cfg(ndelta_knobs)]
    if tune::get("WEIGHPRINT", 0) == 1 {
        let all: Vec<String> = deltas.iter().map(|(d, t)| alloc::format!("{}:{}", d.len(), t.map_or(-1, i128::from))).collect();
        std::eprintln!("NDTWEIGH {chosen:?} {}", all.join(","));
    }
    match chosen {
        Some(k) => deltas.into_iter().nth(k).unwrap_or_default(),
        None => deltas.into_iter().rev().reduce(|lower, d| if lower.0.len() <= d.0.len() { lower } else { d }).unwrap_or_default(),
    }
}

/// [`encode_inner`] at the options' own level.
fn encode_inner_at(base: &[u8], new: &[u8], options: Options) -> Timed {
    if let Some(plan) = call_sites(base, new, options) {
        let mut zeroed = new.to_vec();
        for &(s, e) in &plan.2 {
            zeroed[s..e].fill(0);
        }
        let inner = encode_rest(base, &zeroed, options.below_call_sites());
        drop(zeroed);
        return with_call_sites(plan, inner, options);
    }
    encode_rest(base, new, options)
}

/// The plan of the call-site layer ([`callsite::plan`]) for `base` and `new`, from the default
/// level on.
fn call_sites(base: &[u8], new: &[u8], options: Options) -> Option<callsite::Plan> {
    (Options::layer(options.switch(SW_CALL_SITES), options.tuned().level >= DEFAULT_LEVEL) && tune::get("CALLSITES", 1) == 1)
        .then(|| callsite::plan(base, new))
        .flatten()
}

/// The call-site layer's delta ([`callsite::CALL_SITES`]): its header from `plan`, the taken
/// records' rows coded against the base's, then `inner` (the delta of the new data with their
/// tables zeroed). Taken wherever planned (unchanged tables never are), at every level: a second
/// encode without the layer, kept where smaller, gave the same delta on all but a few pairs for
/// twice the encode of the programs that have the tables (level 3: +0.42% on 1 of 40 ELF pairs,
/// duckdb x64; level 4: 1 of 41, +0.5%, exec round 74; level 5: 1 of 47, +0.53%, exec round 75;
/// level 6: 2 of 85, worst +0.75%, helix Mach-O ARM64, consolidation E1).
fn with_call_sites((base_rows, side, _): callsite::Plan, (inner, inner_time): Timed, options: Options) -> Timed {
    // Above the default level at least level 5: the rows are a few percent of the delta and of
    // its decoding time (40 Rust/C++ pairs at level 3: -0.5% median for +0.1% decode
    // instructions, but +14% encode, which the default level does not pay).
    let own = options.tuned().level;
    let level = if own <= DEFAULT_LEVEL { own } else { own.max(5) };
    let level = u8::try_from(tune::get("CSLEVEL", usize::from(level))).unwrap_or(level);
    let (rows, rows_time) = encode_at_least_as_small_timed(&base_rows, &side, Options { level, ..options.tuned() });
    let mut delta = vec![filter::FILTER_BYTE];
    write_varint(&mut delta, callsite::CALL_SITES);
    write_varint(&mut delta, rows.len() as u64);
    delta.extend_from_slice(&rows);
    delta.extend_from_slice(&inner);
    let time = inner_time.zip(rows_time).map(|(a, b)| a + b);
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        std::eprintln!("NDTCS {} {} {}", side.len(), rows.len(), delta.len());
    }
    (delta, time)
}

/// A delta and its modelled decoding time (cycles beyond the start, as
/// [`encode_at_least_as_small_timed`]'s) where known.
type Timed = (Vec<u8>, Option<u64>);

/// Whether a delta with a layer or filter (`layered`: its size and modelled decoding time) is
/// kept over the same without it (`plain`): where both times are modelled and the level caps
/// decoding time, the smaller within the cap of the faster ([`encode::Config::chosen_body`], as
/// the level's bodies), `plain` on ties; else `None`, the layer's own size rule. Research:
/// `NDT_LAYERCAP=0` always `None`.
fn takes_layer(layered: (usize, Option<u64>), plain: (usize, Option<u64>), (base_len, options): (usize, Options)) -> Option<bool> {
    let (Some(lt), Some(pt)) = (layered.1, plain.1) else { return None };
    if tune::get("LAYERCAP", 1) == 0 {
        return None;
    }
    options.tuned().config().chosen_body(&[(layered.0, lt), (plain.0, pt)], base_len).map(|k| k == 0)
}

/// [`encode_inner`] without the call-site layer.
fn encode_rest(base: &[u8], new: &[u8], options: Options) -> Timed {
    #[cfg(feature = "fonts")]
    if let Some(delta) = with_fonts(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "base64")]
    if let Some(delta) = with_base64(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "words")]
    if let Some(delta) = words::with_words(base, new, options) {
        // Its modelled time only to the weighing of level 6 against level 5 (C1 research).
        return if options.weighed != 0 { delta } else { (delta.0, None) };
    }
    match unfiltered(base, new, options) {
        Unfiltered::Done(delta) => delta,
        Unfiltered::Filter(choice, delta, priced) => {
            let (base, new) = (choice.filtered(base, 0), choice.filtered(new, 1));
            with_filtered((delta, priced), choice, encode_at_least_as_small_timed(&base, &new, options.tuned()), (base.len(), new.len(), options))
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

/// [`encode_with_mut`] without the check value (a layer's inner delta).
pub(crate) fn encode_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Vec<u8> {
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    #[cfg(feature = "std")]
    if let Some(delta) = as_stream(base, new, options) {
        return delta;
    }
    if let Some(signed) = Signed::of(base, new, options)
        && let Some(delta) = signed.encode(new, options, |new| encode_inner_mut(base, new, options.codesign(false)))
    {
        return delta;
    }
    encode_inner_mut(base, new, options).0
}

/// [`encode_with_mut`] after the code signature filter, as [`encode_inner`] (the taken tables
/// zeroed in place, and restored).
fn encode_inner_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    let Some((below, options)) = level_below_own(options, new) else { return encode_inner_mut_at(base, new, options) };
    let deltas = vec![encode_inner_mut_at(base, new, options), encode_inner_mut_at(base, new, below)];
    own_or_below(deltas, (base.len(), options))
}

/// [`encode_inner_mut`] at the options' own level.
fn encode_inner_mut_at(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    if let Some(plan) = call_sites(base, new, options) {
        let kept: Vec<Vec<u8>> = plan.2.iter().map(|&(s, e)| new[s..e].to_vec()).collect();
        for &(s, e) in &plan.2 {
            new[s..e].fill(0);
        }
        let mut zeroed = InPlace::new(&mut *new, |new| {
            for (&(s, e), kept) in plan.2.iter().zip(&kept) {
                new[s..e].copy_from_slice(kept);
            }
        });
        let inner = encode_rest_mut(base, &mut zeroed, options.below_call_sites());
        drop(zeroed);
        return with_call_sites(plan, inner, options);
    }
    encode_rest_mut(base, new, options)
}

/// [`encode_inner_mut`] without the call-site layer.
fn encode_rest_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Timed {
    #[cfg(feature = "fonts")]
    if let Some(delta) = with_fonts(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "base64")]
    if let Some(delta) = with_base64(base, new, options) {
        return (delta, None);
    }
    #[cfg(feature = "words")]
    if let Some(delta) = words::with_words(base, new, options) {
        // Its modelled time only to the weighing of level 6 against level 5 (C1 research).
        return if options.weighed != 0 { delta } else { (delta.0, None) };
    }
    match unfiltered(base, new, options) {
        Unfiltered::Done(delta) => delta,
        Unfiltered::Filter(choice, delta, priced) if filter::in_place(choice.filter) => {
            let lens = (base.len(), new.len(), options);
            choice.apply(base, 0, true);
            let base = InPlace::new(base, |base| choice.apply(base, 0, false));
            choice.apply(new, 1, true);
            let new = InPlace::new(new, |new| choice.apply(new, 1, false));
            let inner = encode_at_least_as_small_timed(&base, &new, options.tuned());
            drop((new, base));
            with_filtered((delta, priced), choice, inner, lens)
        }
        Unfiltered::Filter(choice, delta, priced) => {
            let (base, new) = (choice.filtered(base, 0), choice.filtered(new, 1));
            with_filtered((delta, priced), choice, encode_at_least_as_small_timed(&base, &new, options.tuned()), (base.len(), new.len(), options))
        }
    }
}

/// The code signatures of a new version whose page hashes the decoder may compute
/// ([`codesign`]): their tables, verified, and the slot bytes not among the base's hashes.
struct Signed {
    tables: Vec<codesign::Table>,
    saved: usize,
    base_len: usize,
    /// The decoder's hashing as priced ([`codesign::hash_work`]).
    hashing: u64,
}

impl Signed {
    /// `new`'s signatures, where the level recomputes them ([`Signed::price`]) and they would
    /// save more than they take to describe.
    fn of(base: &[u8], new: &[u8], options: Options) -> Option<Self> {
        Self::price(options.tuned().level, options.switch(SW_CODESIGN))?;
        let tables = codesign::tables(new);
        if tables.is_empty() {
            return None;
        }
        let tables = codesign::verified(new, tables, options.thread_count());
        let saved = codesign::new_slot_bytes(base, new, &tables);
        let hashing = codesign::hash_work(new, &tables);
        (saved > SIGNED_MIN_SAVED).then_some(Self { tables, saved, base_len: base.len(), hashing })
    }

    /// How a level weighs the decoder's hashing time (about 12 cycles a byte of the image
    /// without SHA instructions, as much as decoding a level 3 delta of an executable takes,
    /// 5-10x levels 1-2's; 3.4 on ARM64 Macs, [`codesign::hash_work`]): not at
    /// all at levels 4-6 (`Some(0)`: size first, within the level's cap), at level 3 as its other choices
    /// ([`encode::SLOWDOWN_PRICE`]); levels 0-2 leave the hashes in the delta (`None`):
    /// under level 2's size times decode time rule they would have to be most of the delta.
    /// `NDT_CODESIGN` (research): 0 never, 2 at every level by size alone.
    /// [`Options::codesign`] as asked: `Some(false)` never, `Some(true)` by size alone where
    /// the level would not.
    fn price(level: u8, asked: Option<bool>) -> Option<u64> {
        match (tune::get("CODESIGN", 1), asked) {
            (0, _) | (_, Some(false)) => None,
            (2 | 3, _) => Some(0),
            _ => match level {
                0..=2 => asked.map(|_| 0),
                DEFAULT_LEVEL => Some(encode::SLOWDOWN_PRICE as u64),
                _ => Some(0),
            },
        }
    }

    /// The delta of `new` with the slots zeroed, coded by `encode` (`new` is as it was when
    /// this returns) and wrapped in filter 8, where its size with the hashing time priced as
    /// the level does beats that of the delta with the hashes (`saved` bytes larger, decoding
    /// as fast as the inner delta); else `None`. The inner delta's time is [`delta_work`]'s;
    /// research `NDT_SIGNTIME=1`: its modelled one where known (the caps' [`Timed`], cycles
    /// from the start). That model is the better one for the inner delta (filtered/plain decode
    /// ratios of 33 signed Mach-O tuning pairs at level 3: 1.052x measured against 1.087x,
    /// median), but against it [`codesign::HASH_WORK`], the rate x86-64 slices' hashing is priced
    /// at (SHA-256 without the SHA instructions), takes more of the time: at level 4 two x86-64
    /// slices then lost their filter over the cap (ruff, uv: +27%) where with SHA-NI they decode
    /// 1.03x as slowly as without it. Off until that rate is settled.
    fn encode(self, new: &mut [u8], options: Options, encode: impl FnOnce(&mut [u8]) -> Timed) -> Option<Vec<u8>> {
        let price = Self::price(options.tuned().level, options.switch(SW_CODESIGN))?;
        let kept = codesign::zero(new, &self.tables);
        let mut zeroed = InPlace::new(&mut *new, |new| codesign::restore(new, &self.tables, &kept));
        let (inner, inner_time) = encode(&mut zeroed);
        drop(zeroed);
        let mut delta = vec![filter::FILTER_BYTE];
        write_varint(&mut delta, filter::MACHO_SIGNATURE);
        codesign::write(&self.tables, &mut delta);
        delta.extend_from_slice(&inner);
        // `size (1 + (s - 1) / price) < size + saved` for the slowdown `s` hashing adds.
        // The inner delta's time is known only once it is coded: a refused filter costs a
        // second encode (no bound on that time decides it before).
        let modelled = inner_time.filter(|_| tune::get("SIGNTIME", 0) == 1);
        let (time, hashing) = match modelled {
            // Cycles, at the 4.5 a nanosecond the hashing's rate is priced at.
            Some(t) => (u128::from(t + encode::decode_start(self.base_len)), u128::from(self.hashing) * 9 / 2),
            None => (u128::from(delta_work(&inner, self.base_len, new.len())), u128::from(self.hashing)),
        };
        let pays = (price == 0 || delta.len() as u128 * hashing < self.saved as u128 * u128::from(price) * time)
            && options.tuned().config().capped(7, true, u64::try_from(time + hashing).unwrap_or(u64::MAX), u64::try_from(time).unwrap_or(u64::MAX))
            || tune::get("CODESIGN", 1) == 3;
        #[cfg(ndelta_knobs)]
        if tune::get("LAYERPRINT", 0) == 1 {
            std::eprintln!("NDTSIGN {} {} {} {} {pays}", new.len(), delta.len(), time, hashing);
        }
        pays.then_some(delta)
    }
}

/// Signatures whose new hashes come to fewer bytes than this stay in the delta.
const SIGNED_MIN_SAVED: usize = 64;

/// What [`unfiltered`] leaves: the delta, or the filter to try and the delta so far (empty
/// if there is none to compare with; a container delta's modelled decoding time and the price
/// on it where the level has one, [`container_price`]).
enum Unfiltered {
    Done(Timed),
    Filter(filter::Choice, Timed, Option<(u64, usize)>),
}

/// The filtered delta (`inner`, coded by `choice` for the filtered base and new data of
/// `lens`) if smaller than `delta` (with the charge on its decoding time where priced,
/// [`slowdown_charge`]) or if that is empty, else `delta`; where both decoding times are
/// modelled (no container delta), as [`takes_layer`] weighs them.
fn with_filtered(((delta, delta_time), priced): (Timed, Option<(u64, usize)>), choice: filter::Choice, (inner, inner_time): Timed, (base_len, new_len, options): (usize, usize, Options)) -> Timed {
    let charge = priced.map_or(0, |(time, price)| slowdown_charge(delta.len(), time, decode_time(delta_work(&inner, base_len, new_len)), price));
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        std::eprintln!("NDTFILT {} {new_len} {} {} {charge}", choice.filter, delta.len(), inner.len());
    }
    let filtered = |inner: Vec<u8>| {
        let mut filtered = vec![filter::FILTER_BYTE];
        filter::write(choice, &mut filtered);
        filtered.extend_from_slice(&inner);
        filtered
    };
    let inner_time = inner_time.map(|t| t + filter_work(choice, new_len));
    if delta.is_empty() {
        return (filtered(inner), inner_time);
    }
    let takes = if priced.is_none() { takes_layer((inner.len() + 3, inner_time), (delta.len(), delta_time), (base_len, options)) } else { None };
    if takes.unwrap_or(inner.len() + 3 < delta.len().saturating_add(charge)) { (filtered(inner), inner_time) } else { (delta, delta_time) }
}

/// Modelled cycles of undoing `choice` on `new_len` bytes of decoded data, beyond the inner
/// delta's: [`ARM64_FILTER_WORK`] for the ARM64 code's rewriting (the ARM64 filter, or its bit
/// on the ELF table filters); the table filters' own passes are within the model's error
/// without a term (filters 11, 12, 16: 31 of 34, 60 of 64 and 9 of 10 tuning pairs'
/// filtered/plain decode ratios within 10% of measured).
fn filter_work(choice: filter::Choice, new_len: usize) -> u64 {
    if filter::table_filter(choice.filter) == filter::ARM64 || choice.filter & filter::ARM64_CODE != 0 {
        tune::get("F1WORK", ARM64_FILTER_WORK) as u64 * new_len as u64 / 10
    } else {
        0
    }
}

/// Tenths of a cycle per output byte the decoder takes to undo the ARM64 filter: fitted to the
/// filtered/plain library decode ratios of 17 level 4 tuning pairs (12 programs, Mach-O and ELF;
/// in process, one thread, least of 7): without it the model put the filtered delta at 0.935x
/// its measured ratio (median; 13 within 10%), with it 1.004 (16 within 10%, out of fold by
/// program; CLI decodes gave 4.9). Research: `NDT_F1WORK`.
const ARM64_FILTER_WORK: usize = 41;

/// Tenths of a cycle per base byte the decoding of a DEX delta with remapped offsets takes beyond
/// its inner delta's modelled time (remapping the base): the inner codings' cap counts it on
/// both sides ([`Options::outer_work`]). Measured on 15 tuning DEX files (9 programs, levels 1-5,
/// one thread, min of 7 interleaved, task-clock): 5.5-7.7 cycles a base byte by level, median 6;
/// on library decodes (in process) the ratios between their codings fit as well from 4 to 7.
/// Without it, a level 4 coding 41% smaller was refused at a modelled 1.64x of the fastest
/// (antennapod classes3: measured 1.11x).
const DEX_LAYER_WORK: u64 = 60;

/// The filter [`unfiltered`] tries at `options`' level ([`filter::choice`]), with level 4's rules
/// and Go's function table above the default level.
fn filter_choice(base: &[u8], new: &[u8], options: Options) -> Option<filter::Choice> {
    let choice = filter::choice(base, new, options.tuned().level, options.jvm_maps())
        // Level 4 (level 5's parse once) is for faster encodes: not the ARM64 code with the
        // table filters, which costs an encode more; and of an ARM64 image's two filters, the
        // ARM64 one and its fallback (the unwind tables', which never lost), only the fallback,
        // not both to compare (14 ARM64 tuning pairs at level 4: the same size at the median,
        // +1.5% at most, for 0.56-0.78x the encode; exec round 74).
        .map(|c| if options.single { filter::fallback(c, base, new).unwrap_or(filter::Choice { filter: c.filter & !filter::ARM64_CODE, ..c }) } else { c });
    // Go's function table from level 4 up too ([`filter::with_go`]), without the ARM64 code
    // filter, which the format does not pair with it. Research: `NDT_GOABOVE=0` up to the default
    // level only.
    if options.tuned().level > DEFAULT_LEVEL && tune::get("GOABOVE", 1) == 1 {
        let tables = choice.map(|c| filter::Choice { filter: c.filter & !filter::ARM64_CODE, ..c });
        let go = filter::with_go(tables, base, new);
        if go.is_some_and(|g| g.filter & filter::GO_FUNCS != 0) {
            return go;
        }
    }
    choice
}

/// Everything of [`encode_with`] but the coding of filtered inputs.
fn unfiltered(base: &[u8], new: &[u8], options: Options) -> Unfiltered {
    if options.tuned().level == 0 {
        return Unfiltered::Done((encode_raw(base, new, options, false), None));
    }
    let choice = filter_choice(base, new, options);
    // The DEX and PE filters never lost: no unfiltered delta to compare with.
    if choice.is_some_and(|c| c.filter == filter::DEX_OFFSETS)
        && let Some((maps, remapped)) = dex::maps(base, new)
            .filter(|maps| !maps.is_identity())
            .map(|maps| {
                let remapped = dex::remap(base, &maps);
                (maps, remapped)
            })
            .filter(|(_, remapped)| remapped != base)
    {
        let mut table = Vec::new();
        dex::write_maps(&maps, &mut table);
        let mut delta = vec![filter::FILTER_BYTE];
        write_varint(&mut delta, filter::DEX_OFFSETS);
        write_varint(&mut delta, table.len() as u64);
        delta.extend_from_slice(&table);
        // Each place the maps change costs the delta without them a literal and a copy to set
        // right, about a byte, so that one can be the smaller only where they change fewer
        // places than they take bytes. Coding it wherever the delta came out under 4 KB took
        // 6-9x the encode of light updates (9-11 MB DEX: L3 1.8-2.9G instructions, 13.5-16.9G
        // with it; 72-240 KB against 0.6-3.9 KB).
        let places = changed_places(base, &remapped, delta.len());
        let maps_len = delta.len();
        delta.extend_from_slice(&encode_at_least_as_small(&remapped, new, options.tuned().outer_work(DEX_LAYER_WORK * base.len() as u64 / 10)));
        if places < maps_len {
            let body = encode_at_least_as_small(base, new, options.tuned());
            if body.len() < delta.len() {
                return Unfiltered::Done((body, None));
            }
        }
        return Unfiltered::Done((delta, None));
    }
    let choice = choice.filter(|c| c.filter != filter::DEX_OFFSETS);
    let never_lost = choice.is_some_and(|c| filter::never_lost(c.filter));
    let ((delta, delta_time), priced) = {
        #[cfg(feature = "containers")]
        // The fastest level leaves archives compressed: rebuilding their streams costs about
        // as much as compressing them again, which loses wherever bandwidth is plentiful. So
        // does level 2 in executables: their embedded streams (Go's compressed assets) never
        // paid for their rebuild there (0 of 162 matrix pairs smaller, 37% of the CPU time;
        // gitea 28.0.0 -> 28.1.0 11.0 -> 2.8 s for the same bytes); level 3 keeps them (11 of
        // 162 smaller, gitea 1.93x).
        let expand = Options::layer(options.switch(SW_CONTAINERS), options.tuned().level > 1 && !(options.tuned().level == 2 && filter::executable(new)))
            && tune::get("CONTAINERS", 1) == 1
            && (container::has_control_bytes(new) || container::has_control_bytes(base));
        #[cfg(not(feature = "containers"))]
        let expand = false;
        // Level 2 codes the plain delta first, the budget a container must beat with its
        // charge for decoding more slowly (`container::encode`; office documents' level 2 encode
        // 22x level 1's for containers that then lost).
        let level2 = options.tuned().level == 2;
        let plain = (expand && level2).then(|| phases::during("plain", 0, || plain_delta(base, new, options)));
        #[cfg(feature = "containers")]
        let budget = plain.as_ref().map(|(plain, _)| (plain.len(), decode_time(delta_work(plain, base.len(), new.len()))));
        #[cfg(feature = "containers")]
        let expanded = if expand { container::encode(base, new, options, true, budget) } else { Err(false) };
        #[cfg(not(feature = "containers"))]
        let expanded: Result<(Vec<u8>, u64, bool), bool> = Err(false);
        // Levels 2 and 3 put their price on the modelled decoding time ([`container_price`];
        // level 2's, a size times decode time product: an arXiv paper's PDF, 1,177,246 bytes
        // decoded in 420 ms through 204 MB of streams, against 1,591,311 in 13 ms plain); levels
        // 4 and up keep the containers wherever smaller.
        let weigh = |(delta, time, _): (Vec<u8>, u64, bool)| (delta, decode_time(time));
        // There, PNG images may cost more to rebuild than they save, and the documents
        // around them (an OpenDocument file's thumbnail) less: the container without them
        // too (odt edits of 295 bytes otherwise came to 22,682, plain).
        #[cfg(feature = "containers")]
        let without_png = match &expanded {
            Ok((.., true)) | Err(true) if level2 => container::encode(base, new, options, false, budget).ok().map(weigh),
            _ => None,
        };
        // Level 3 tries it where the container with them does not pay its price (coding both
        // took its encode of OpenDocument spreadsheets to 1.78x).
        let price = container_price(options.tuned().level).filter(|_| expand);
        #[cfg(feature = "containers")]
        let pngs = !level2 && price.is_some() && matches!(expanded, Ok((.., true)) | Err(true));
        #[cfg(feature = "containers")]
        let expanded = expanded.ok().map(weigh);
        #[cfg(not(feature = "containers"))]
        let (expanded, without_png) = (expanded.ok().map(weigh), None::<(Vec<u8>, u64)>);
        let priced = |time: u64| price.map(|price| (time, price));
        match expanded {
            // A container delta this much smaller than the data leaves the plain delta no chance
            // (level 2, which coded the plain delta first, weighs them).
            Some((expanded, time)) if !level2 && expanded.len() * CONTAINER_SURE <= new.len() => ((expanded, None), priced(time)),
            // The table filters lost only where the container layer found streams; there the
            // filtered delta stands in for the plain one against the container delta (Go
            // programs with compressed assets: coding all three took about 1.5x two).
            None if never_lost && without_png.is_none() => ((Vec::new(), None), None),
            Some((expanded, time)) if never_lost && !level2 => ((expanded, None), priced(time)),
            expanded => {
                let (delta, delta_time) = plain.unwrap_or_else(|| phases::during("plain", 0, || fallback_delta(base, new, choice, options)));
                let plain_time = decode_time(delta_work(&delta, base.len(), new.len()));
                let charged = |(expanded, time): &(Vec<u8>, u64)| {
                    expanded.len() + price.map_or(0, |price| slowdown_charge(expanded.len(), *time, plain_time, price))
                };
                #[cfg(feature = "containers")]
                let later = || if pngs { container::encode(base, new, options, false, budget).ok().map(weigh) } else { None };
                #[cfg(not(feature = "containers"))]
                let later = || -> Option<(Vec<u8>, u64)> { None };
                // Level 2 coded the container without PNG images too: the one charged less.
                let best = match (expanded, without_png) {
                    (Some(a), Some(b)) => Some(if charged(&b) < charged(&a) { b } else { a }),
                    (a, b) => a.or(b),
                };
                let pays = |c: &(Vec<u8>, u64)| charged(c) < delta.len();
                #[cfg(ndelta_knobs)]
                container_print(best.as_ref(), (delta.len(), plain_time));
                match best.filter(pays).or_else(|| later().filter(pays)) {
                    Some((expanded, time)) => ((expanded, None), priced(time)),
                    None => ((delta, delta_time), None),
                }
            }
        }
    };
    match choice {
        Some(choice) => Unfiltered::Filter(choice, (delta, delta_time), priced),
        // Level 2's choices, and the zstd frame where asked for at another level
        // ([`Options::zstd_after`]: a frame decodes about as fast as level 1's delta, and its time
        // is not modelled). No layer above level 2 weighs times.
        None if options.tuned().level == 2 || options.switch(SW_ZSTD_AFTER) == Some(true) => {
            let (delta, time) = if options.tuned().level == 2 { (raw_if_faster(base, new, delta, options), None) } else { (delta, delta_time) };
            Unfiltered::Done(zstd_after(base, new, options, &delta).map_or((delta, time), |frame| (frame, None)))
        }
        None => Unfiltered::Done((delta, delta_time)),
    }
}

/// Research (`NDT_CONTPRINT=1`): a container delta's size and modelled decoding time against the
/// plain delta's, where the level weighs them.
#[cfg(ndelta_knobs)]
fn container_print(container: Option<&(Vec<u8>, u64)>, (plain, plain_time): (usize, u64)) {
    if tune::get("CONTPRINT", 0) == 1 {
        std::eprintln!("NDTCONT {} {} {plain} {plain_time}", container.map_or(0, |c| c.0.len()), container.map_or(0, |c| c.1));
    }
}

/// The delta the container delta must beat where the plain one was not coded: the fallback
/// filter's ([`filter::fallback`]) where `choice` has one, else the plain delta.
fn fallback_delta(base: &[u8], new: &[u8], choice: Option<filter::Choice>, options: Options) -> Timed {
    match choice.and_then(|c| filter::fallback(c, base, new)) {
        Some(other) => {
            let (base, new) = (other.filtered(base, 0), other.filtered(new, 1));
            let inner = encode_at_least_as_small_timed(&base, &new, options.tuned());
            with_filtered(((Vec::new(), None), None), other, inner, (base.len(), new.len(), options))
        }
        None => plain_delta(base, new, options),
    }
}

/// The delta without the container layer, with its modelled decoding time where known.
fn plain_delta(base: &[u8], new: &[u8], options: Options) -> Timed {
    encode_at_least_as_small_timed(base, new, options.tuned())
}

/// Level 2's choice for mostly new binary data (fonts with new outlines, variable fonts): one
/// zstd frame compressed after the base, where clearly smaller than `delta`. zstd's optimal
/// parse and entropy coding fit such data better than the fast layout's static tables, at the
/// same decoding speed or better (Playfair Italic VF 0→4, 1.9 MB: 864,625 bytes decoded in
/// 10 ms against 774,000 in 4 ms; a 15.7 MB CJK font 0→4: 5.10 MB against 4.59 MB).
#[cfg(feature = "zstd")]
fn zstd_after(base: &[u8], new: &[u8], options: Options, delta: &[u8]) -> Option<Vec<u8>> {
    let _phase = phases::enter("zstd_after", 0);
    if !options.zstd
        || options.switch(SW_ZSTD_AFTER) == Some(false)
        || tune::get("ZSTDAFTER", 1) == 0
        || new.len() < if is_sfnt(new) { ZSTD_AFTER_MIN_FONT } else { ZSTD_AFTER_MIN }
        || base.len().saturating_add(new.len()) > options.lim().get(limits::at::ZSTD_AFTER_MAX)
        || delta.len() * ZSTD_AFTER_SHARE < new.len()
        || delta.len() >= new.len() - new.len() / ZSTD_AFTER_FRESH
        || encode::looks_textual(new)
        || encode::looks_random(new)
    {
        return None;
    }
    let frame = ndelta_zstd::compress_after(base, new, ZSTD_AFTER_LEVEL)?;
    (frame.len() + 1 < delta.len() / 100 * ZSTD_AFTER_PERCENT).then(|| {
        let mut out = Vec::with_capacity(frame.len() + 1);
        out.push(ZSTD_AFTER_BYTE);
        out.extend_from_slice(&frame);
        out
    })
}

/// Whether `d` starts as an OpenType font does (TrueType or CFF outlines, or a collection).
#[cfg(feature = "zstd")]
fn is_sfnt(d: &[u8]) -> bool {
    matches!(d.get(..4), Some([0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf"))
}

#[cfg(not(feature = "zstd"))]
fn zstd_after(_: &[u8], _: &[u8], _: Options, _: &[u8]) -> Option<Vec<u8>> {
    None
}

/// [`zstd_after`] is tried for new data of at least `ZSTD_AFTER_MIN` bytes (with the base and new
/// data at most [`Limits::zstd_after_max`], default 8 MiB: the tables grow with the window) whose delta is at least
/// `1 / ZSTD_AFTER_SHARE` of it, and less than all but `1 / ZSTD_AFTER_FRESH` (nearly all of it
/// new and already compressed: on 760 matrix pairs the frame won on none of the 51 above 0.8),
/// and kept if at most `ZSTD_AFTER_PERCENT` percent of the delta. Its frames were kept for
/// deltas 0.14-0.46 of the new data (fonts with new outlines, executables) and 0.65-0.78 (PDFs).
/// Only where it is cheap (user, 2026-10-27): about 0.2 s per MiB of base and new data. Up to
/// 32 MiB, on 599 matrix pairs it ran on 42 for 57.8 s and was kept on 15 fonts (3.08 MB
/// saved); up to 8 MiB 5.2 s, 9 kept (0.58 MB). Above, it lost on every executable (yq, kind:
/// 3.2-4.1 s each for a frame 6-7% larger) and won ~10% on six CJK and icon fonts in 2.5-5.8 s.
#[cfg(feature = "zstd")]
const ZSTD_AFTER_MIN: usize = 1 << 20;
/// Fonts from 32 KiB (2026-10-29, LOG): at level 2 on the matrix fonts, 98 of 590 pairs took
/// the frame (geo -3.3% per file, 43% of files >1% smaller, none larger) for 0.86x encode
/// speed; the other kinds gained nearly nothing below 1 MiB (images -0.03%, executables -0.01%)
/// for 0.89-0.96x encode speed.
#[cfg(feature = "zstd")]
const ZSTD_AFTER_MIN_FONT: usize = 32 << 10;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_SHARE: usize = 8;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_FRESH: usize = 8;
#[cfg(feature = "zstd")]
const ZSTD_AFTER_PERCENT: usize = 97;
/// libzstd's level 18 parser (btultra): level 19's (btultra2, a second pass) made the frames
/// 0.01-0.08% smaller in total (95 fonts, 216 executables) for 10-15% more encode time.
#[cfg(feature = "zstd")]
const ZSTD_AFTER_LEVEL: i32 = 18;

/// Level 2's choice for small edits of large data: the level 0 delta where it is larger by at
/// most `1/JOIN_MARGIN` (a near-tie, as for every coding that decodes faster) and decodes as
/// pieces of the base and delta written straight out. Decoding then builds no
/// copy of the new data in memory, whose page faults decided such decodes (a 1 MB translation
/// catalog: 45 bytes in 2.90 ms against level 0's 65 in 2.42).
fn raw_if_faster(base: &[u8], new: &[u8], delta: Vec<u8>, options: Options) -> Vec<u8> {
    let _phase = phases::enter("raw_if_faster", 0);
    if new.len() < RAW_PIECES_MIN || delta.len() * RAW_SHARE > new.len() {
        return delta;
    }
    // The pieces check below reads only raw written as one stream, so the alternative is that
    // one (exec round 64; a knobs build with `NDT_RAWPLAN=0` codes it from the workers' plan).
    let raw = encode_raw(base, new, options, raw_plan_mode() != 0);
    if raw.len() <= delta.len() + delta.len().checked_div(tune::get("RAWTIE", JOIN_MARGIN)).unwrap_or(0)
        && matches!(raw::pieces(base, &raw, Lim::none(usize::MAX)), Ok(Some(_)))
    {
        raw
    } else {
        delta
    }
}

/// [`raw_if_faster`] applies from this size of new data, to deltas at most `1 / RAW_SHARE` of
/// it.
const RAW_PIECES_MIN: usize = 256 << 10;
/// The logical jobs of level 0's raw plan ([`raw_plan_mode`] 2, the default; exec round 64).
const RAW_PLAN_JOBS: usize = 8;
/// Bytes a segment of segmented raw output adds at most against one stream: its two length
/// varints (at most 10 bytes each for any slice) and its first base copy's offset from cursor 0
/// rather than from the cursor before (at most 10).
const RAW_SEGMENT_FRAMING: usize = 30;
const RAW_SHARE: usize = 64;

/// The places where `a` and `b` differ (runs of differing bytes, and their lengths), counted
/// up to `limit`.
fn changed_places(a: &[u8], b: &[u8], limit: usize) -> usize {
    let n = a.len().min(b.len());
    let (mut places, mut k) = (usize::from(a.len() != b.len()), 0);
    while places < limit {
        k += encode::match_len(&a[k..n], &b[k..n]);
        if k == n {
            break;
        }
        places += 1;
        while k < n && a[k] != b[k] {
            k += 1;
        }
    }
    places
}

/// A delta without its version byte, no larger than the next lower level's: the levels above
/// the default parse differently, not strictly better, so each also tries the ones below (levels 5
/// and 6 not level 4's parse, [`level4_inside`]), but level 4, level 5's parse once
/// (`Options::single`). The default does not, to keep its speed, nor level 2, whose deltas are
/// for fast decoding (level 1's of a CSV were smaller but decoded half as fast).
fn encode_at_least_as_small(base: &[u8], new: &[u8], options: Options) -> Vec<u8> {
    encode_at_least_as_small_timed(base, new, options).0
}

/// [`encode_at_least_as_small`] and the kept body's modelled decoding time, where known (cycles
/// beyond the start, [`encode::Config::chosen_body`]).
fn encode_at_least_as_small_timed(base: &[u8], new: &[u8], options: Options) -> (Vec<u8>, Option<u64>) {
    encode_chain(base, new, options, None)
}

/// How level 5 or 6 (coding its own chain, [`encode_chain`]) holds level 4's delta.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level4 {
    /// Not at all: the chain goes from level 5 straight to the default level.
    Neither,
    /// Level 4's own delta, weighed with the chain's bodies at the level's cap
    /// ([`encode::Config::chosen_body`]).
    Own,
    /// A body of the internal level 4 in the chain, as a level of its own.
    Body,
    /// Both (research).
    Both,
}

/// How level 5 or 6 (`level`) holds level 4's delta for `new` ([`Level4`]). Text: level 4's own
/// delta ([`Level4::Own`]), as its level 4 parse is level 5's own, so the delta costs its coding
/// only (core rounds 34-35, 860 text tuning pairs: level 5 encodes in 0.83 of the time per pair,
/// level 6 in 0.92, total size unchanged). Where the bodies' times are modelled the cap may keep a
/// faster, larger body, as between the chain's own bodies; layers above the chain (words,
/// containers) choose apart, so a public level 5 can still be larger than level 4. Other data:
/// not at all ([`Level4::Neither`]), as there level 4's delta needs a parse of its own (level 5
/// prices binary literals for the mixed models) and it rarely won, by little (core round 41:
/// executables' level 5 encodes in 0.74 of the time, fonts' in 0.83, the median size unchanged;
/// of 172 tuning fonts at level 5, 6 larger, 3 by over 2%, one CJK font by 16.5%). With `knobs`, `NDT_L5L4` / `NDT_L6L4`
/// choose: 0 [`Level4::Body`], 1 [`Level4::Own`], 2 [`Level4::Both`], 3 (the rule above, the
/// default), 4 (as 2 for text, as 0 for other data), 5 (as 1 for text, as 0 for other data: the
/// rule before round 41), 6 [`Level4::Neither`].
fn level4_inside(new: &[u8], level: u8, own: bool) -> Level4 {
    let knob = match level {
        5 if own => tune::get("L5L4", 3),
        6 if own => tune::get("L6L4", 3),
        _ => 0,
    };
    let text = || encode::looks_textual(new);
    match knob {
        1 => Level4::Own,
        2 => Level4::Both,
        3 | 5 if text() => Level4::Own,
        3 | 6 => Level4::Neither,
        4 if text() => Level4::Both,
        _ => Level4::Body,
    }
}

/// Level 4's options ([`Options::level`]) with the caller's (level 5's or 6's) other settings:
/// from level 6 also without its order-2 text model and zstd's high levels.
const fn level4_options(options: Options) -> Options {
    Options { level: 5, single: true, order2: false, zstd_high: false, word_parts: true, ..options.with_switch(SW_XZ_HIGH, options.xz_high_at(5)) }
}

/// The levels [`encode_chain`] codes for `options` at `level`, highest first (the smallest delta
/// wins, the lower level on ties: it decodes at least as fast; level 6's mixed models took 5x level
/// 3's fast layout's cycles for the same 40 bytes of a 54 KB source file), and whether level 4's
/// own delta is weighed with them ([`level4_inside`]).
fn chain_of(new: &[u8], options: Options, level: u8) -> (Vec<Options>, bool) {
    let mut chain = vec![options];
    // Level 2 codes binaries in level 1's layout, which decodes as fast from level 1's own
    // parse, sometimes smaller (fonts: 12,433 against 14,224 bytes); on text level 1 decoded
    // slower (a CSV in 12 ms against 6).
    if level == 2 && !encode::looks_textual(new) {
        chain.push(Options { level: 1, ..options });
    }
    // Research (level 4 trial): `NDT_FALLBACK=0` tries no lower level, `NDT_FALLBACK=3` goes
    // straight to level 3.
    // Levels 5 and 6 code no body of the internal level 4: level 5's chain is 5, 3, level 6's
    // 6, 5, 3; text weighs level 4's own delta (coded below, from their parses) ([`level4_inside`]).
    let mode = level4_inside(new, level, !options.single);
    let four = matches!(mode, Level4::Own | Level4::Both);
    // Level 6 weighing level 5's own delta ([`level_below_own`]) codes only its own body (or
    // level 5's parse in its coding) and the default level's, the anchor of its cap.
    let own_only = level == Options::MAX_LEVEL && options.weighed & Weigh::OWN_ONLY != 0;
    if own_only && options.weighed & Weigh::NO_OWN_PARSE != 0 {
        chain[0] = options.lower(5);
    }
    // Research `NDT_L6L5=2`: without the default level's body.
    if own_only && options.weighed & Weigh::NO_DEFAULT == 0 {
        chain.push(options.lower(DEFAULT_LEVEL));
    }
    let four = four && !own_only;
    if !options.single && !own_only {
        loop {
            let last = chain[chain.len() - 1].level.min(Options::MAX_LEVEL);
            if matches!(mode, Level4::Own | Level4::Neither) && last == 5 {
                chain.push(options.lower(DEFAULT_LEVEL));
                break;
            }
            let fallback = tune::get("FALLBACK", usize::from(last) - 1);
            if last <= 2 || last == DEFAULT_LEVEL || fallback == 0 {
                break;
            }
            let lower = u8::try_from(fallback.min(usize::from(last) - 1)).unwrap_or(DEFAULT_LEVEL);
            // Level 6's level 5 takes the random-data rule above too, and then stops there.
            if lower == 5 && tune::get("RANDL4", 1) == 1 && encode::looks_random(new) {
                chain.push(Options { single: true, ..options.lower(lower) });
                break;
            }
            chain.push(options.lower(lower));
        }
    }
    (chain, four)
}

/// [`encode_at_least_as_small_timed`] with the suffix array and the parses of a level that
/// codes this one too (`lent`).
fn encode_chain(base: &[u8], new: &[u8], options: Options, lent: Option<(&encode::SaCell, &encode::ParseMemo)>) -> (Vec<u8>, Option<u64>) {
    let level = options.level.min(Options::MAX_LEVEL);
    // Level 5 codes data that looks random throughout (compressed packages kept compressed) as
    // level 4 does: its own body and the lower levels' came within 0.07% of level 4's at 2.5x
    // the time (72 package pairs: CPU 1,244 -> 504 s, +0.07%, nftables +0.33%; 432 images
    // 0.94x, +0.01%; fonts unchanged). Level 6 keeps all three.
    let options = if level == 5 && !options.single && tune::get("RANDL4", 1) == 1 && encode::looks_random(new) {
        Options { single: true, ..options }
    } else {
        options
    };
    let (chain, four) = chain_of(new, options, level);
    // Small inputs are one or a few segments, so each body alone leaves threads idle: they are
    // coded at once (larger ones fill every thread on their own).
    let threads = if new.len() < PARALLEL_BODIES_BELOW {
        let levels: Vec<u8> = chain.iter().map(|o| o.level).collect();
        options.job_threads(new.len(), &levels)
    } else {
        1
    };
    // One suffix array for the chain, over its own level's limit ([`encode::SaCell`]); level 4's
    // own delta inside level 5 borrows it (the same limit: level 4 is level 5's table, once).
    let own = (encode::SaCell::new(options.config().sa_max()), encode::ParseMemo::new());
    let (sa, memo) = lent.unwrap_or((&own.0, &own.1));
    let memo = (four || lent.is_some()).then_some(memo);
    let over_cap: Vec<core::sync::atomic::AtomicBool> = chain.iter().map(|_| core::sync::atomic::AtomicBool::new(false)).collect();
    // Set-aside codings only where the chain weighs times (above the default level), and, as a
    // research option, for the fastest level's body (level 1's own, level 2's of binary data) its
    // parse written as level 0's (`Shared::encode_whole`, `NDT_KEEPRAW=1`).
    let raw_too = level <= 2 && tune::get("KEEPRAW", 0) == 1;
    let alternatives: Vec<Alternatives> = if level > DEFAULT_LEVEL || raw_too { chain.iter().map(|_| sync::Lock::new(Vec::new())).collect() } else { Vec::new() };
    // Parses are kept only from bodies whose parse level 4's could be (level 5 and below): level
    // 6's settings are never level 4's, and its parses would only take memory.
    let memo_of = |o: Options| memo.filter(|_| o.level <= 5);
    let unpriced: Vec<core::sync::atomic::AtomicBool> = chain.iter().map(|_| core::sync::atomic::AtomicBool::new(false)).collect();
    let mut bodies = parallel(chain.len(), threads, |k| encode_body(base, new, chain[k], (sa, memo_of(chain[k])), (&over_cap[k], &unpriced[k], alternatives.get(k))));
    // A level above the default that codes only its own body, where its cap refused a smaller
    // coding for its decoding time, also codes the default level's and weighs the two within its
    // cap (an x86 PE fzf build at level 4: its own coding without approximate copies 4x the size
    // of level 3's, which decodes within level 4's cap). Only there: the encode of such pairs
    // only, kept where its time is modelled.
    // Research (an option with an encode cost): `NDT_L4LOWER=N` also where its own body is at
    // most N bytes (level 3's parse beat level 5's by a few bytes on small text deltas).
    // Which bodies are the default level's ([`encode::Config::chosen_body_with`]).
    let mut default: Vec<bool> = chain.iter().zip(&unpriced).map(|(o, u)| o.level == DEFAULT_LEVEL && !u.load(core::sync::atomic::Ordering::Relaxed)).collect();
    let small = bodies[0].0.len() <= tune::get("L4LOWER", 0);
    if chain.len() == 1 && level > DEFAULT_LEVEL && (over_cap[0].load(core::sync::atomic::Ordering::Relaxed) || small) {
        #[cfg(ndelta_knobs)]
        if tune::get("LOWERPRINT", 0) == 1 {
            std::eprintln!("NDTLOWER {} {}", new.len(), bodies[0].0.len());
        }
        let lower = Options { single: false, ..options.lower(DEFAULT_LEVEL) };
        let lower_unpriced = core::sync::atomic::AtomicBool::new(false);
        let body = encode_body(base, new, lower, (sa, memo), (&core::sync::atomic::AtomicBool::new(false), &lower_unpriced, None));
        if body.1.is_some() {
            bodies.push(body);
            default.push(!lower_unpriced.load(core::sync::atomic::Ordering::Relaxed));
        }
    }
    // The codings the bodies' encoders set aside (level 5's parse without the mixed literal
    // models where the mixed coding was kept, level 4's coding of it): finished deltas, weighed
    // with the bodies, so that the cap refusing a body's coding leaves its other one rather than
    // a lower level's larger body.
    // Each right after its body: on ties the lower level's body wins, as it decodes at least
    // as fast.
    let mut set_aside: Vec<Vec<(Vec<u8>, Option<u64>)>> = alternatives.iter().map(|a| core::mem::take(&mut *a.lock())).collect();
    // Level 4's own delta, weighed with the bodies like one of them, just above the chain's
    // level 3 body: it codes level 5's parse where that is its parse too ([`encode::ParseMemo`]),
    // and its level 3 body is level 5's.
    if four {
        let level4 = encode_chain(base, new, level4_options(options), Some((sa, memo.unwrap_or(&own.1))));
        #[cfg(ndelta_knobs)]
        if tune::get("L5L4CHECK", 0) == 1 {
            // Research check: the same delta as level 4 coded on its own.
            let alone = encode_at_least_as_small_timed(base, new, level4_options(options));
            assert!(alone.0 == level4.0 && alone.1 == level4.1, "level 4 inside level 5 differs: {} vs {}", level4.0.len(), alone.0.len());
        }
        let at = chain.iter().position(|o| o.level <= DEFAULT_LEVEL).unwrap_or(chain.len());
        bodies.insert(at, level4);
        default.insert(at, false);
        set_aside.insert(at.min(set_aside.len()), Vec::new());
    }
    if set_aside.iter().any(|a| !a.is_empty()) {
        (bodies, default) = with_set_aside(bodies, set_aside, &default);
    }
    // Above the default level, where every body's decoding time is modelled, the level's cap
    // between them ([`encode::Config::chosen_body`]); else the smallest. Not level 2's binaries
    // (its own body and level 1's): there the model put 29 of 52 bodies it refused within the
    // 1.25x cap, measured, 13% larger for nothing (99 tuning executables, LOG 2026-11-08 core
    // round 23).
    let times: Option<Vec<(usize, u64)>> = bodies.iter().map(|(body, time)| time.map(|t| (body.len(), t))).collect();
    let chosen = times
        .filter(|_| level > DEFAULT_LEVEL)
        .and_then(|times| options.tuned().config().chosen_body_with(&times, base.len(), default.iter().position(|&d| d)));
    #[cfg(ndelta_knobs)]
    if tune::get("LAYERPRINT", 0) == 1 {
        let all: Vec<String> = bodies.iter().map(|(b, t)| alloc::format!("{}:{}", b.len(), t.map_or(-1, i128::from))).collect();
        std::eprintln!("NDTBODY {level} {} {} {chosen:?} {}", base.len(), new.len(), all.join(","));
    }
    if let Some(k) = chosen {
        bodies.into_iter().nth(k).unwrap_or_default()
    } else {
        bodies
            .into_iter()
            .rev()
            .reduce(|below, body| if below.0.len() <= body.0.len() { below } else { body })
            .unwrap_or_default()
    }
}

/// `bodies` (each the default level's where `default` says so) with the codings their encoders
/// set aside (`set_aside`), each right after its body; those are never the default level's.
fn with_set_aside(bodies: Vec<Timed>, mut set_aside: Vec<Vec<Timed>>, default: &[bool]) -> (Vec<Timed>, Vec<bool>) {
    let mut all = Vec::with_capacity(bodies.len() + set_aside.len());
    let mut flags = Vec::with_capacity(all.capacity());
    for (k, body) in bodies.into_iter().enumerate() {
        all.push(body);
        flags.push(default.get(k).copied().unwrap_or(false));
        let aside = set_aside.get_mut(k).map(core::mem::take).unwrap_or_default();
        flags.extend(aside.iter().map(|_| false));
        all.extend(aside);
    }
    (all, flags)
}

/// [`encode_one`] of text, with the delta's modelled decoding time where it is the kept body of
/// [`encode_at_least_as_small`] (no filter, container or stream around it: the same delta);
/// else [`encode_one`]'s delta and no time.
#[cfg(feature = "words")]
pub(crate) fn encode_text_timed(base: &[u8], new: &[u8], options: Options) -> (Vec<u8>, Option<u64>) {
    let level = options.tuned().level;
    // The word layer's inner text (`Options::text`) is never a container: its control bytes are
    // the layer's word codes. Taken as one, every word-layer delta came back untimed, and the
    // caps it is weighed under could not apply (a lockfile kept at 5.8x the decoding time for
    // 0.5%; consolidation C9).
    #[cfg(feature = "containers")]
    let containers = options.switch(SW_CONTAINERS) != Some(false) && !options.text && (container::has_control_bytes(new) || container::has_control_bytes(base));
    #[cfg(not(feature = "containers"))]
    let containers = false;
    if level < DEFAULT_LEVEL || containers || filter::choice(base, new, level, options.jvm_maps()).is_some() {
        return (encode_one(base, new, options), None);
    }
    encode_at_least_as_small_timed(base, new, options.tuned())
}

/// Inputs below this size code the bodies of [`encode_at_least_as_small`] in parallel.
const PARALLEL_BODIES_BELOW: usize = 4 << 20;

/// Encoding time of each level's body in nanoseconds per KiB of new data: medians on one core
/// over text pairs of 64 KiB to 1 MiB of the tuning histories (level 0 0.2-0.3 ns a byte, 1
/// 0.3-0.5, 2 and 3 2.6, 4 8-10, 5 90-110, 6 140-160).
const BODY_NS_PER_KIB: [usize; 7] = [250, 400, 2_600, 2_600, 9_000, 100_000, 150_000];
/// Starting and joining a thread (scoped, on one core: 30 µs).
const THREAD_START_NS: usize = 30_000;
/// A job is given its own thread from this many times [`THREAD_START_NS`]: at most a tenth more
/// processor time for nine tenths of the time it can save. Below that, threads cost more than
/// they gave: level 5 on pairs under 4 KiB took 1.3 times the processor time with threads (and
/// a fresh thread page-faults its tables anew, level 6 1.6 times); splices of a microsecond
/// took 75 µs.
const THREAD_WORTH: usize = 10;

/// Finished deltas of a body that its encoder set aside ([`encode::Shared::take_alternatives`]),
/// with their modelled decoding times: the level chain weighs them with its bodies.
type Alternatives = sync::Lock<Vec<(Vec<u8>, Option<u64>)>>;

/// Adds the codings `shared` set aside to `alternatives` as deltas of `new`.
fn set_aside(base: &[u8], new: &[u8], shared: &encode::Shared<'_>, alternatives: Option<&Alternatives>) {
    let Some(alternatives) = alternatives else { return };
    if let Some(raw) = shared.take_raw_alternative() {
        alternatives.lock().push((raw, None));
    }
    for ((body, layout), time) in shared.take_alternatives() {
        let mut delta = Vec::with_capacity(16 + body.len());
        coded_header(&mut delta, base, new, layout_code(layout));
        delta.extend_from_slice(&body);
        alternatives.lock().push((delta, Some(time)));
    }
}

/// A delta without its version byte, with its modelled decoding time where known (cycles
/// beyond the delta's start, [`encode::Shared::encode_whole`]); a suffix array of `base` and
/// `new` comes from `sa`.
fn encode_body(base: &[u8], new: &[u8], options: Options, (sa, memo): (&encode::SaCell, Option<&encode::ParseMemo>), (over_cap, unpriced, alternatives): (&core::sync::atomic::AtomicBool, &core::sync::atomic::AtomicBool, Option<&Alternatives>)) -> (Vec<u8>, Option<u64>) {
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    let prefix = encode::match_len(base, new);
    let suffix = encode::common_suffix(&base[prefix..], &new[prefix..]);
    let inserted = new.len() - prefix - suffix;
    let simple = (inserted <= SPLICE_MAX && tune::get("NOSPLICE", 0) == 0)
        .then(|| splice(base, new, prefix, suffix));
    if let Some(simple) = &simple
        && inserted <= SPLICE_ALWAYS
    {
        let time = encode::Work::splice_time(base.len(), new.len(), inserted, simple.len());
        return (simple.clone(), Some(time));
    }
    let threads = options.thread_count();
    let cfg = options.config().for_changed(inserted);
    // Small edits mostly need only the base around them: try that first, and index all of the
    // base only when the result is big enough for distant matches to matter.
    let changed = base.len().saturating_sub(prefix + suffix);
    let mut near = None;
    if base.len() >= LAZY_INDEX_MIN_BASE
        && changed * 8 <= base.len()
        && inserted <= LAZY_INDEX_MAX_INSERTED
    {
        let index =
            encode::Shared::build_sharing(base, new, (prefix, suffix), cfg.near_only(), threads, sa).with_abandon().sharing_parses(memo).stretching_high(options.stretch_high);
        let index = if alternatives.is_some() { index.keeping_alternatives() } else { index };
        let coded = code(
            base,
            new,
            &index,
            threads,
            simple.as_deref(),
            (prefix, suffix),
        );
        if index.over_cap() {
            over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        if index.unpriced() {
            unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        set_aside(base, new, &index, alternatives);
        if !index.abandoned() {
            if coded.0.len() <= LAZY_INDEX_ACCEPT {
                return coded;
            }
            near = Some(coded);
        }
    }
    let shared = encode::Shared::build_sharing(base, new, (prefix, suffix), cfg, threads, sa).sharing_parses(memo).stretching_high(options.stretch_high);
    let shared = if alternatives.is_some() { shared.keeping_alternatives() } else { shared };
    let coded = code(
        base,
        new,
        &shared,
        threads,
        simple.as_deref(),
        (prefix, suffix),
    );
    if shared.over_cap() {
        over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    if shared.unpriced() {
        unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    set_aside(base, new, &shared, alternatives);
    // Distant candidates can also mislead the parse: keep whichever came out smaller, where
    // both decoding times are modelled within the level's cap of the faster
    // ([`encode::Config::chosen_body`]; an ARM64 rg build at level 4: the coding from the
    // nearby base kept approximate copies at 2.2x the cycles of the whole base's, which had
    // refused them, by 40% fewer bytes).
    let Some(near) = near else {
        return coded;
    };
    let chosen = match (near.1, coded.1) {
        (Some(nt), Some(ct)) => cfg.chosen_body(&[(near.0.len(), nt), (coded.0.len(), ct)], base.len()),
        _ => None,
    };
    if chosen.map_or(near.0.len() < coded.0.len(), |k| k == 0) { near } else { coded }
}

/// Level 0: the fastest level's parse, written raw ([`raw`]); large inputs are parsed in
/// windows on all threads, as level 1 parses them.
fn encode_raw(base: &[u8], new: &[u8], options: Options, whole: bool) -> Vec<u8> {
    let prefix = encode::match_len(base, new);
    let suffix = encode::common_suffix(&base[prefix..], &new[prefix..]);
    // One changed region of a few bytes: a splice, decoded with two copies (the raw operations
    // took 12.1 bytes for a one-character change in 119 text files, the splice 4.0).
    let inserted = new.len() - prefix - suffix;
    if inserted <= SPLICE_ALWAYS {
        return splice(base, new, prefix, suffix);
    }
    let cfg = Options::level(1).config().raw();
    let threads = options.thread_count();
    let shared = encode::Shared::build(
        base,
        Some(new),
        Some((prefix, suffix)),
        new.len(),
        cfg,
        threads,
    );
    let textual = shared.looks_textual(new);
    // The plan (segments, windows) from the data and [`RAW_PLAN_JOBS`] logical jobs, the
    // workers only running it (exec round 64; the default since core round 36). Research
    // (knobs builds, [`raw_plan_mode`]): 1 the serial plan, 0 the workers.
    let plan = match raw_plan_mode() {
        _ if whole => 1,
        1 => 1,
        2..=4 => RAW_PLAN_JOBS,
        _ => threads,
    };
    let (plan, missing) = if textual { shared.work_threads(new, plan) } else { (shared.binary_work_threads(new, plan), 0) };
    let min_log = if textual { MIN_SEGMENT_LOG } else { MIN_BINARY_SEGMENT_LOG };
    let segment = 1usize << (new.len() / (2 * plan).max(1)).max(1).ilog2().max(min_log);
    let split = plan > 1 && new.len() >= 2 * segment;
    // Text the level would parse as one stream, parsed instead in windows that also copy from
    // the new data before them, as level 1 does where that pays ([`prefixed_text`]), and
    // written as one stream.
    // (Where the level splits text in segments, prefixed windows were 0.7-10.8% smaller and
    // 1.0-1.38x slower: fair12-14 0->4 pairs of 4-22 MB on two threads.)
    let prefixed = (textual && !split)
        .then(|| prefixed_starts(new, &shared, plan, missing))
        .flatten()
        .and_then(|(starts, cursors)| shared.prefixed_raw_ops(new, &starts, &cursors, threads));
    let parts = if let Some(ops) = prefixed {
        vec![(0, ops)]
    } else if split {
        parallel(new.len().div_ceil(segment), threads, |k| {
            let start = k * segment;
            let window = &new[start..(start + segment).min(new.len())];
            let cursor = shared.cursor_for(window, start);
            (cursor, shared.raw_ops(window, start, cursor))
        })
    } else {
        vec![(0, shared.raw_ops(new, 0, 0))]
    };
    // Research (`NDT_RAWPLAN=3`): windows written as one stream where that one decodes as
    // pieces (the direct path), else segmented.
    let raw = if parts.len() > 1 && raw_plan_mode() == 3 {
        let one = raw::encode_one(base, new, &parts, (prefix, suffix));
        if matches!(raw::pieces(base, &one, Lim::none(usize::MAX)), Ok(Some(_))) { one } else { raw::encode(base, new, &parts, (prefix, suffix)) }
    } else if parts.len() > 1 && raw_plan_mode() == 4 {
        // Research (`NDT_RAWPLAN=4`): segmented, unless one stream is smaller by the near tie
        // (`1/JOIN_MARGIN`). One stream saves at most the segments' framing and each first
        // operation's base offset ([`RAW_SEGMENT_FRAMING`] each), so it is written only for
        // deltas where that can be the margin.
        let segmented = raw::encode(base, new, &parts, (prefix, suffix));
        if segmented.len() <= RAW_SEGMENT_FRAMING * parts.len() * JOIN_MARGIN {
            let one = raw::encode_one(base, new, &parts, (prefix, suffix));
            if one.len() + one.len() / JOIN_MARGIN < segmented.len() { one } else { segmented }
        } else {
            segmented
        }
    } else {
        raw::encode(base, new, &parts, (prefix, suffix))
    };
    if inserted <= SPLICE_MAX {
        let simple = splice(base, new, prefix, suffix);
        if simple.len() <= raw.len() {
            return simple;
        }
    }
    raw
}

/// Codes `new` with the index `shared`, or as a splice or stored bytes when smaller.
fn code(
    base: &[u8],
    new: &[u8],
    shared: &encode::Shared<'_>,
    threads: usize,
    simple: Option<&[u8]>,
    (prefix, suffix): (usize, usize),
) -> (Vec<u8>, Option<u64>) {
    let inserted = new.len() - prefix - suffix;
    // About two segments per logical job ([`plan_jobs`]: the plan's, not the workers'), each at
    // least the level's smallest segment; `threads` only runs the jobs.
    let textual = shared.looks_textual(new);
    let plan = plan_jobs(threads);
    let (plan, missing) = if textual { shared.work_threads(new, plan) } else { (plan, 0) };
    // New text mostly not in the base copies from itself, also across segments: parsed
    // apart, they lost that (a 4 MB YAML from a 71 KB one: 307 → 368 KB in 1 MiB segments).
    let min_log = if textual && base.len() * 2 >= new.len() {
        shared.text_segment_log()
    } else if textual {
        MIN_SEGMENT_LOG
    } else {
        shared.min_binary_segment_log(MIN_BINARY_SEGMENT_LOG)
    };
    let mut segment_log = (new.len() / (2 * plan).max(1))
        .max(1)
        .ilog2()
        .max(min_log);
    if !textual && shared.small_binary_segments() {
        segment_log = min_log;
    }
    let segment = 1usize << segment_log;
    let one_stream = new.len() >= 2 * segment && shared.one_stream(new, textual, segment);
    // Binary data the level would code as one stream is coded so only, not also in the plan's
    // segments to keep the smaller: with 8 logical jobs one thread coded both, and the stream
    // won on most pairs (tuning executables at levels 4-6: 1.51-1.69x the encode instructions
    // of a one-job plan; coded so only, 1.000x, the bytes the same on 88 of 99 pair-levels and
    // 0.04-0.56% larger in total; core round 36). Research: `NDT_BINPLAN=0` codes both.
    let plan = if !textual && one_stream && tune::get("BINPLAN", 1) == 1 { 1 } else { plan };
    let mut coded = Vec::with_capacity(16 + new.len() / 8);
    let time;
    // Text whose segments would decode on one thread anyway: parsed in windows on the threads
    // its work pays for, each window copying also from the new data before it, as one stream,
    // where each window's parse pays for that (not light edits: 22 MB of JSON at level 3,
    // 3,588 bytes as one stream, 4,220 so).
    let prefixed = (textual && !one_stream && new.len().div_ceil(segment) <= SEGMENTS_PER_THREAD)
        .then(|| prefixed_text(new, shared, (plan, threads), missing))
        .flatten();
    if let Some(((body, layout), prefixed_time)) = prefixed {
        coded_header(&mut coded, base, new, layout_code(layout));
        coded.extend_from_slice(&body);
        time = prefixed_time;
    } else if plan > 1 && new.len() >= 2 * segment && textual && !one_stream {
        // Text is parsed in windows on all threads, then coded both ways: as independent
        // segments (decoded in parallel) and as one stream, whose model keeps learning across
        // the windows. One stream must be clearly smaller to give up parallel decoding.
        let count = new.len().div_ceil(segment);
        let starts: Vec<usize> = (0..count).map(|k| k * segment).collect();
        let window = |k: usize| &new[starts[k]..(starts[k] + segment).min(new.len())];
        let cursors: Vec<usize> = (0..count)
            .map(|k| shared.cursor_for(window(k), starts[k]))
            .collect();
        let windows = shared.encode_windows(new, &starts, &cursors, threads);
        let mut segmented = Vec::with_capacity(16 + new.len() / 8);
        coded_header(&mut segmented, base, new, LAYOUT_SEGMENTED);
        write_varint(&mut segmented, u64::from(segment_log));
        for ((body, layout), cursor) in windows.segments.iter().zip(&cursors) {
            write_varint(&mut segmented, *cursor as u64);
            write_varint(
                &mut segmented,
                ((body.len() as u64) << 2) | layout_code(*layout),
            );
            segmented.extend_from_slice(body);
        }
        let (body, layout) = windows.joined;
        // The segments would decode on one thread per `SEGMENTS_PER_THREAD` of them: below
        // that, joining gives up no decoding thread and keeps whatever it saves, less what the
        // level prices its decoding more slowly (`Shared::join_weights`).
        let parallel = count.div_ceil(SEGMENTS_PER_THREAD).min(plan).max(1);
        let margin = if parallel == 1 { 0 } else { body.len() / JOIN_MARGIN };
        let (wj, ws) = shared.join_weights(new, windows.times.0, windows.times.1, parallel > 1);
        // Windows that copy from the ones before have only the joined stream.
        if windows.segments.is_empty() || (body.len() + margin) as u128 * wj < segmented.len() as u128 * ws {
            coded_header(&mut coded, base, new, layout_code(layout));
            coded.extend_from_slice(&body);
            time = windows.times.0;
        } else {
            coded = segmented;
            time = windows.times.1;
        }
    } else if ((plan > 1 && (!one_stream || !textual))
        || (shared.small_binary_segments() && !textual))
        && new.len() >= 2 * segment
    {
        (coded, time) = binary_segments(base, new, shared, (plan, threads), segment_log, one_stream);
    } else {
        let ((body, layout), whole_time) = shared.encode_whole(new);
        coded_header(&mut coded, base, new, layout_code(layout));
        coded.extend_from_slice(&body);
        time = whole_time;
    }
    // A splice decodes in two copies and its stored bytes.
    let splice_time = |len: usize| Some(encode::Work::splice_time(base.len(), new.len(), inserted, len));
    match simple {
        Some(simple) if simple.len() <= coded.len() => (simple.to_vec(), splice_time(simple.len())),
        _ if coded.len() > inserted + STORED_MARGIN => {
            let stored = splice(base, new, prefix, suffix);
            if stored.len() < coded.len() {
                let time = splice_time(stored.len());
                (stored, time)
            } else {
                (coded, time)
            }
        }
        _ => (coded, time),
    }
}

/// Text parsed in windows on `threads` threads, each window copying also from the new data
/// before it, and coded as one stream; `None` where the level has no such windows, `new` is
/// less than two, there is one thread or the windows' parse does not pay for their prefill
/// (`missing`: the share of unmatched samples, [`encode::Shared::missing_share`]) for any window
/// size giving two. The windows are about two per thread, at least the level's `parse_window`
/// bytes, larger where those do not pay: each indexes what is before it, and 1 MiB windows of
/// 22 MB of JSON on two threads took twice as long as two per thread at level 3.
fn prefixed_text(new: &[u8], shared: &encode::Shared<'_>, (plan, threads): (usize, usize), missing: usize) -> Option<encode::Coding> {
    let (starts, cursors) = prefixed_starts(new, shared, plan, missing)?;
    shared.prefixed_windows(new, &starts, &cursors, threads, &[])
}

/// The starts and base cursors of [`prefixed_text`]'s windows, if it has them.
fn prefixed_starts(new: &[u8], shared: &encode::Shared<'_>, jobs: usize, missing: usize) -> Option<(Vec<usize>, Vec<usize>)> {
    let least = shared.parse_window();
    if least == 0 || new.len() < 2 * least || jobs < 2 {
        return None;
    }
    // About two per logical job, at least the floor; at levels 2-3 larger while a window's
    // parse does not pay for its prefill, as long as there are two.
    let mut window = 1usize << (new.len() / (2 * jobs)).max(1).ilog2().max(least.ilog2());
    while !shared.prefix_pays(new.len(), window, missing) {
        if !shared.windows_grow() {
            return None;
        }
        window *= 2;
        if 2 * window > new.len() {
            return None;
        }
    }
    let count = new.len().div_ceil(window);
    let starts: Vec<usize> = (0..count).map(|k| k * window).collect();
    let cursors: Vec<usize> = starts.iter().map(|&s| shared.cursor_for(&new[s..(s + window).min(new.len())], s)).collect();
    Some((starts, cursors))
}

/// The logical jobs a coding's plan is made for (its windows, segments and starts, and the
/// decoding threads its joins assume): [`PLAN_JOBS`], whatever the worker count, so that the
/// delta's bytes do not depend on the thread count or the machine (user's decision 2026-11-12,
/// thread policy D). The size floors of segments and windows bound the jobs by the data;
/// `threads` only runs them. Research (knobs builds, `NDT_PLAN`): 0 the workers (before core
/// round 36), 1 one job (the one-thread plan on any number of workers), 2 the default.
pub(crate) fn plan_jobs(threads: usize) -> usize {
    match plan_mode() {
        1 => 1,
        2 => PLAN_JOBS,
        _ => threads,
    }
}

/// The plan's mode ([`plan_jobs`]): 2 in every build but a knobs build that sets `NDT_PLAN`.
fn plan_mode() -> usize {
    tune::get("PLAN", 2)
}

/// Level 0's raw plan ([`encode_raw`]): it follows the coded plan ([`plan_mode`]); a knobs build
/// may set it apart (`NDT_RAWPLAN`, research values 3 and 4 included).
fn raw_plan_mode() -> usize {
    tune::get("RAWPLAN", plan_mode())
}

/// The logical jobs of every plan: segments, windows, streamed rounds and the container probe's
/// pieces are cut for 8 jobs on any number of workers (core rounds 32-33 and 36, exec round 64).
const PLAN_JOBS: usize = 8;

/// Binary data coded in segments of `1 << segment_log` bytes; where the level would code it as
/// one stream (`one_stream`), also so, kept where smaller by `1/JOIN_MARGIN`.
fn binary_segments(
    base: &[u8],
    new: &[u8],
    shared: &encode::Shared<'_>,
    (plan, threads): (usize, usize),
    segment_log: u32,
    one_stream: bool,
) -> (Vec<u8>, Option<u64>) {
    let segment = 1usize << segment_log;
    let mut coded = Vec::with_capacity(16 + new.len() / 8);
    // Binary data at the levels with small segments is coded alike on any number of
    // threads: one stream lost to segments on gh by 33%.
    coded_header(&mut coded, base, new, LAYOUT_SEGMENTED);
    write_varint(&mut coded, u64::from(segment_log));
    let count = new.len().div_ceil(segment);
    let window = |k: usize| &new[k * segment..((k + 1) * segment).min(new.len())];
    let cursors: Vec<usize> = (0..count)
        .map(|k| shared.cursor_for(window(k), k * segment))
        .collect();
    let parsed = shared.parse_segments(new, segment, &cursors, threads);
    let (parts, shift, segments_time) = shared.encode_segments(new, segment, &cursors, threads, &parsed);
    let mut chosen_time = segments_time;
    if shift > 0 {
        coded.clear();
        coded_header(&mut coded, base, new, LAYOUT_SEGMENTED);
        write_varint(&mut coded, u64::from(segment_log + shift));
    }
    for (body, layout, cursor, units) in &parts {
        write_varint(&mut coded, *cursor as u64);
        if *units == 1 {
            write_varint(&mut coded, ((body.len() as u64) << 2) | layout_code(*layout));
        } else {
            // A group of segments coded as one: its size in segments and its layout.
            write_varint(&mut coded, ((body.len() as u64) << 2) | LAYOUT_SEGMENTED);
            write_varint(&mut coded, *units as u64);
            write_varint(&mut coded, layout_code(*layout));
        }
        coded.extend_from_slice(body);
    }
    // Heavily changed data whose segments decode on one thread anyway: the windows parsed in
    // parallel, each copying also from the new data before it, coded as one stream, kept
    // where smaller (at level 3 priced by its decoding time, `Shared::join_weights`). Fonts and images of 2-32 MiB from earlier sets at level 3 (170 pairs):
    // -1.4%, encode +21%; packages -0.8% (1.9x); executables -0.17% (+31%). A 6 MB CFF font
    // adding 10,000 glyphs: 2,051,823 -> 1,866,108 bytes (LOG 2026-10-30). Level 3 only
    // (`binary_window_prefix`; tuning sets 2026-11-02: packages -0.4% and decoded 9x faster).
    // Research (`NDT_BINWIN=2`): at any segment count, the sizes printed.
    let every = tune::get("BINWIN", 1) == 2;
    if !one_stream
        && (count <= SEGMENTS_PER_THREAD || every)
        && shared.binary_window_prefix()
        && coded.len() * encode::PREFIX_NEW_SHARE >= new.len()
        && tune::get("BINWIN", 1) >= 1
    {
        let starts: Vec<usize> = (0..count).map(|k| k * segment).collect();
        // The first window sees no data before it: its parse as a segment is the same.
        let kept: Vec<_> = parsed.iter().take(1).map(|(ops, cfg, _)| Some((ops, *cfg))).collect();
        if let Some(((body, layout), time)) = shared.prefixed_windows(new, &starts, &cursors, threads, &kept) {
            let mut joined = Vec::with_capacity(16 + body.len());
            coded_header(&mut joined, base, new, layout_code(layout));
            joined.extend_from_slice(&body);
            #[cfg(ndelta_research)]
            if every {
                let (whole, _) = shared.encode_segment(new, 0, 0);
                eprintln!("binwin: {count} segments {} prefixed windows joined {} one stream {}", coded.len(), joined.len(), whole.len());
            }
            let (wj, ws) = shared.join_weights(new, time, segments_time, count > SEGMENTS_PER_THREAD);
            if joined.len() as u128 * wj < coded.len() as u128 * ws {
                coded = joined;
                chosen_time = time;
            }
        }
    }
    if one_stream {
        // Binary data the level would code as one stream: coded so too, and kept where smaller
        // by `1/JOIN_MARGIN` when it gives up decoding on several threads (and priced by its
        // decoding time at level 3).
        let ((body, layout), time) = shared.encode_segment_timed(new, 0, 0);
        let parallel = count.div_ceil(SEGMENTS_PER_THREAD).min(plan).max(1);
        let margin = if parallel == 1 { 0 } else { body.len() / JOIN_MARGIN };
        let (wj, ws) = shared.join_weights(new, time, segments_time, parallel > 1);
        if (body.len() + margin) as u128 * wj < coded.len() as u128 * ws {
            coded.clear();
            coded_header(&mut coded, base, new, layout_code(layout));
            coded.extend_from_slice(&body);
            chosen_time = time;
        }
    }
    (coded, chosen_time)
}

fn layout_code(layout: encode::Layout) -> u64 {
    match layout {
        encode::Layout::Inline => LAYOUT_INLINE,
        encode::Layout::Separated => LAYOUT_SEPARATED,
        encode::Layout::Fast => LAYOUT_FAST,
    }
}

/// A group of segments holding a changed archive entry (inner layout `LAYOUT_SEGMENTED`): the
/// base slice's length, then a delta of the group's bytes against `base[cursor..]` of that
/// length, a container-layer delta wherever the entry was expanded.
fn archive_entry(base: &[u8], body: &[u8], len: usize, cursor: usize, lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let (slice, used) = read_varint(body)?;
    let end = usize::try_from(slice)
        .ok()
        .and_then(|s| cursor.checked_add(s))
        .filter(|&e| e <= base.len())
        .ok_or(Error::Corrupt)?;
    layers::check_inner(layers::Kind::Archive, &body[used..])?;
    decode_one(&base[cursor..end], &body[used..], lim.with_out(len))
}

/// The segments of an archive entry's group ([`archive_entry`]) whose delta is a plain
/// segmented one, each as (cursor, layout, body, bytes it rebuilds) against `base[slice]`,
/// with that slice: a streaming decoder decodes and writes them in order, rather than the
/// entry whole first (a 1.7 GB tar in a zip took as much memory again, then waited to be
/// written). `None` for other groups (such as container layers), which are decoded whole.
#[cfg(feature = "std")]
pub(crate) fn archive_segments(base_len: usize, body: &[u8], len: usize, cursor: usize) -> Option<(core::ops::Range<usize>, Vec<Part<'_>>)> {
    let (slice, used) = read_varint(body).ok()?;
    let end = usize::try_from(slice).ok().and_then(|s| cursor.checked_add(s)).filter(|&e| e <= base_len)?;
    let delta = &body[used..];
    if delta.first()? & 3 != 0b10 || layers::check_inner(layers::Kind::Archive, delta).is_err() {
        return None;
    }
    let (head, used) = read_varint(delta).ok()?;
    let (layout, zigzag) = parse_header(head);
    if layout != LAYOUT_SEGMENTED || len_after(end - cursor, zigzag).ok()? != len {
        return None;
    }
    let (segment, parts) = segment_parts(end - cursor, &delta[used..], len).ok()?;
    let mut at = 0;
    let parts = parts
        .into_iter()
        .map(|(cursor, layout, body, units)| {
            let bytes = units.saturating_mul(segment).min(len - at);
            at += bytes;
            (cursor, layout, body, bytes)
        })
        .collect();
    Some((cursor..end, parts))
}

/// Whether a group of `units` segments with inner layout `layout` is valid: a group of one of
/// the coding layouts covers at least two segments; an archive entry at least one.
pub(crate) fn group_valid(units: usize, layout: u64) -> bool {
    match layout {
        LAYOUT_INLINE | LAYOUT_SEPARATED | LAYOUT_FAST => units >= 2,
        LAYOUT_SEGMENTED => units >= 1,
        _ => false,
    }
}

/// Decoded segments' memory, for the next segments to decode into (see
/// [`fast::decode_into`]): parallel decoding otherwise touched new memory for every segment
/// (ELF arm64 caddy, 27 segments: 13,267 page faults against 2,321 on one thread).
#[cfg(feature = "std")]
#[derive(Debug, Default)]
pub(crate) struct Buffers(sync::Lock<Vec<Vec<u8>>>);

#[cfg(feature = "std")]
impl Buffers {
    pub(crate) fn take(&self) -> Vec<u8> {
        self.0.lock().pop()
            .unwrap_or_default()
    }

    /// Keeps `buffer` for a later [`Buffers::take`] (one without room is dropped: taken, it
    /// would hide a buffer that has some).
    pub(crate) fn give(&self, buffer: Vec<u8>) {
        if buffer.capacity() > 0 {
            self.0.lock().push(buffer);
        }
    }
}

/// A segment of a segmented delta: where its base cursor starts, its layout, its body and how
/// many segments it covers.
type Part<'a> = (usize, u64, &'a [u8], usize);

/// The segment size and the segments of a segmented delta's body `data` (after its header) for
/// `new_len` bytes from a `base_len`-byte base.
pub(crate) fn segment_parts(base_len: usize, data: &[u8], new_len: usize) -> Result<(usize, Vec<Part<'_>>), Error> {
    let (segment, parts, rest) = segment_entries(base_len, data, new_len);
    rest.map(|()| (segment, parts))
}

/// [`segment_parts`] up to the first entry that does not read, and why it does not (or that
/// bytes follow the last one): decoders decode the entries before it first, so that every entry
/// point names the first fault in the delta's order, as one streaming it meets them.
pub(crate) fn segment_entries(base_len: usize, data: &[u8], new_len: usize) -> (usize, Vec<Part<'_>>, Result<(), Error>) {
    let (mut segment, mut parts) = (0, Vec::new());
    let rest = read_segments(base_len, data, new_len, (&mut segment, &mut parts));
    (segment, parts, rest)
}

/// The segment size and the entries of [`segment_entries`], as read.
fn read_segments<'a>(base_len: usize, data: &'a [u8], new_len: usize, (segment, parts): (&mut usize, &mut Vec<Part<'a>>)) -> Result<(), Error> {
    let mut pos = 0;
    let next = |pos: &mut usize| -> Result<u64, Error> {
        let (value, used) = read_varint(data.get(*pos..).ok_or(Error::Truncated)?)?;
        *pos += used;
        Ok(value)
    };
    let log = next(&mut pos)?;
    if !segment_log_valid(log, new_len) {
        return Err(Error::Corrupt);
    }
    // A segment larger than the address space (32-bit targets) is longer than any data here:
    // as many segments as on 64-bit, one.
    *segment = usize::try_from(1u64 << log).unwrap_or(usize::MAX);
    let count = new_len.div_ceil(*segment);
    let max_body = max_body(log);
    parts.reserve(count.min(data.len()));
    let mut covered = 0;
    while covered < count {
        let cursor = usize::try_from(next(&mut pos)?)
            .ok()
            .filter(|&c| c <= base_len)
            .ok_or(Error::Corrupt)?;
        let word = next(&mut pos)?;
        let (units, layout) = if word & 3 == LAYOUT_SEGMENTED {
            let units = usize::try_from(next(&mut pos)?)
                .ok()
                .filter(|&u| u <= count - covered)
                .ok_or(Error::Corrupt)?;
            let layout = next(&mut pos)?;
            if !group_valid(units, layout) {
                return Err(Error::Corrupt);
            }
            trace!("segment group", layout);
            (units, layout)
        } else {
            trace!("segment", word & 3);
            (1, word & 3)
        };
        if word >> 2 > max_body.saturating_mul(units as u64) {
            return Err(Error::Corrupt);
        }
        let len = usize::try_from(word >> 2).map_err(|_| Error::Corrupt)?;
        let body = data
            .get(pos..pos.saturating_add(len))
            .ok_or(Error::Truncated)?;
        pos += len;
        parts.push((cursor, layout, body, units));
        covered += units;
    }
    // The delta ends with its last segment.
    if pos != data.len() {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Whether `log` is a segmented delta's for `new_len` bytes (FORMAT.md, "Segmented layout"): 16 to
/// 40, some new data, and more than half a segment of it unless `log` is 16 (one segment takes the
/// least `log` that holds it).
pub(crate) fn segment_log_valid(log: u64, new_len: usize) -> bool {
    (16..=40).contains(&log) && u64::try_from(new_len).unwrap_or(u64::MAX) > if log == 16 { 0 } else { 1 << (log - 1) }
}

/// The most bytes an entry of a segmented delta (`1 << log`-byte segments) may take per segment it
/// covers (FORMAT.md, "Segmented layout"): a stream decoder holds an entry's body before it
/// decodes it, so this bounds what it holds; every path refuses a longer body.
pub(crate) const fn max_body(log: u64) -> u64 {
    (1 << log) * 2 + (1 << 20)
}

/// The literals a separated layout's body `body` of `len` bytes decodes before its copies (the
/// count its header gives, at most `len`; a fault is the decoder's to name), taken from `lim`.
fn literals<'a>(body: &[u8], len: usize, lim: Lim<'a>) -> Result<sync::Hold<'a>, Error> {
    let count = read_varint(body).map_or(0, |(header, _)| header >> codec::MODE_BITS);
    lim.take(usize::try_from(count).ok().filter(|&c| c <= len).unwrap_or(0))
}

/// Decodes one segment of `len` bytes coded in `layout` into `out`, which must take all of it.
fn decode_segment_into(base: &[u8], body: &[u8], (layout, len, cursor): (u64, usize, usize), out: &mut codec::Out<'_>, lim: Lim<'_>) -> Result<(), Error> {
    match layout {
        LAYOUT_INLINE => codec::decode_output(base, body, len, cursor, out, &mut codec::Spare::default()),
        LAYOUT_SEPARATED => {
            let _literals = literals(body, len, lim)?;
            codec::decode_separated_output(base, body, len, cursor, out, &mut codec::Spare::default())
        }
        LAYOUT_FAST => fast::decode_output(base, body, len, cursor, out),
        LAYOUT_SEGMENTED => {
            // The entry's output, held until it is in its place; its base a slice of this one.
            let hold = lim.hold(0)?;
            let keep = hold.keeper().base_kept(true);
            out.buf.extend_from_slice(&archive_entry(base, body, len, cursor, keep.lim(len))?);
            Ok(())
        }
        _ => Err(Error::Corrupt),
    }?;
    if out.written()? == len { Ok(()) } else { Err(Error::Corrupt) }
}

/// Decodes one segment of `len` bytes coded in `layout` into a [`codec::Output`] in the memory
/// of `buffer`, its long base copies left out as holes if `holes` (for a writer, which fills them
/// from `base`). Not inlined: each of its callers would take a copy of all the layouts' decoders.
#[cfg(feature = "std")]
#[inline(never)]
pub(crate) fn decode_segment_output(
    base: &[u8],
    body: &[u8],
    (layout, len, cursor): (u64, usize, usize),
    buffer: Vec<u8>,
    holes: bool,
    lim: Lim<'_>,
) -> Result<codec::Output, Error> {
    #[cfg(ndelta_knobs)]
    let t0 = std::time::Instant::now();
    let mut output = codec::Output::reusing(buffer, holes);
    codec::decode_in(&mut output, len, |out| decode_segment_into(base, body, (layout, len, cursor), out, lim))?;
    // Research (`NDT_SEGTIME=1`): each segment's layout, body and output bytes, decoding time
    // in nanoseconds and literal mode (8: none), what `segment_work` is fitted to, and with
    // `NDT_DSTAT=1` its decode counters (on one thread).
    #[cfg(ndelta_knobs)]
    if tune::get("SEGTIME", 0) == 1 {
        let mode = if layout == LAYOUT_SEPARATED { read_varint(body).map_or(9, |(h, _)| h & 7) } else { 8 };
        std::eprintln!("SEGTIME {layout} {} {len} {} {mode} {}", body.len(), t0.elapsed().as_nanos(), tune::work::take());
    }
    if output.len() == len { Ok(output) } else { Err(Error::Corrupt) }
}

/// Decodes the independent segments of a large delta in parallel, each straight into its place
/// in the output, in `out`'s memory (its contents are dropped).
fn decode_segmented(base: &[u8], data: &[u8], new_len: usize, mut out: Vec<u8>, lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    let (segment, parts, read) = segment_entries(base.len(), data, new_len);
    out.clear();
    out.try_reserve_exact(new_len).map_err(|_| Error::TooLarge)?;
    let mut places = Vec::with_capacity(parts.len());
    // Each place is prepared by the thread that decodes it (`codec::Out::start`).
    let mut rest = &mut out.spare_capacity_mut()[..new_len];
    for &(_, _, _, units) in &parts {
        let len = units.saturating_mul(segment).min(rest.len());
        let (place, after) = core::mem::take(&mut rest).split_at_mut(len);
        places.push(sync::Lock::new(Some(place)));
        rest = after;
    }
    let work = parts.iter().map(|&(_, layout, body, units)| segment_work(layout, body, units.saturating_mul(segment))).sum();
    // Archive entries hold memory of their own: inside layers holding some, one at a time.
    let threads = if lim.holding() && parts.iter().any(|p| p.1 == LAYOUT_SEGMENTED) { 1 } else { decode_threads(parts.len(), (parts.len(), work)) };
    let done = parallel(parts.len(), threads, |k| {
        let (cursor, layout, body, _) = parts[k];
        let place = places[k].lock().take().ok_or(Error::Corrupt)?;
        let (at, len) = (place.as_ptr(), place.len());
        let mut out = codec::Out::plain(codec::Buf::new(place));
        decode_segment_into(base, body, (layout, len, cursor), &mut out, lim)?;
        assert!(out.buf.is_at(at), "decoded into the place given");
        Ok(())
    });
    drop(places);
    done.into_iter().collect::<Result<(), Error>>()?;
    read?;
    // The places cover `new_len` bytes (`segment_parts`) and each was decoded whole.
    if rest.is_empty() {
        #[allow(unsafe_code)]
        // SAFETY: every byte of the spare capacity below `new_len` is in one place, and each
        // place was written whole through its `Buf` (`decode_segment_into`).
        unsafe {
            out.set_len(new_len);
        }
        Ok(out)
    } else {
        Err(Error::Corrupt)
    }
}

/// Rebuilds the data a delta was made from, given the same `base`: the earlier version, or a
/// history ending with the versions the delta was made after (any of them given whole or as
/// deltas; versions before those it needs may be left out). Only the deltas needed are decoded.
/// Every delta made against one version also decodes after a history ending with it.
///
/// A few bytes of delta can describe gigabytes of output, as any compressed format can. For
/// deltas from untrusted sources use [`decode_with`] with [`DecodeOptions::max_output`].
///
/// # Errors
///
/// Returns [`Error::NeedsEarlier`] if the delta, or a delta it needs, reaches back further
/// than `base` does, or another error if the delta is malformed or does not belong to `base`.
pub fn decode<B: Base + ?Sized>(base: &B, delta: &[u8]) -> Result<Vec<u8>, Error> {
    base.decode_after(delta, Lim::none(usize::MAX), history::Token(()))
}

/// Like [`decode`], with decoder settings: the most output to accept (for deltas from untrusted
/// sources: [`DecodeOptions::max_output`]) and the threads to use.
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
/// Keep one per thread (decodes take `&mut self`; `Decoder` is `Send`, not `Sync`). It holds on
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
#[derive(Debug, Default)]
pub struct Decoder {
    spare: codec::Spare,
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

/// [`decode_one`] changing `base` in place for a filter that can restore it (and restoring it).
#[cfg(any(feature = "std", feature = "containers"))]
pub(crate) fn decode_one_mut(base: &mut [u8], delta: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
        let (choice, inner) = filter::split(rest)?;
        if choice.filter == filter::MACHO_SIGNATURE {
            let (tables, inner) = signed_inner(inner)?;
            let mut out = decode_one_mut(base, inner, lim)?;
            codesign::fill(&mut out, &tables, lim.limited())?;
            return Ok(out);
        }
        if choice.filter == callsite::CALL_SITES {
            let (rows, inner) = call_sites_inner(inner)?;
            let mut out = decode_one_mut(base, inner, lim)?;
            callsite::fill(&mut out, base, rows, lim)?;
            return Ok(out);
        }
        if filter::in_place(choice.filter) && inner.first().is_some_and(|&b| is_core(b)) {
            #[cfg(ndelta_knobs)]
            let base_len = base.len();
            // The filter's scratch, held while the base is filtered: it is undone (and its scratch
            // made again) once the inner delta is decoded.
            let held = lim.hold(choice.scratch(base, lim))?;
            choice.apply(base, 0, true);
            let filtered = Filtered::new(base, |base| choice.apply(base, 0, false), held.lim(lim.out));
            let out = decode_one(&filtered, inner, filtered.lim(lim.out));
            drop(filtered);
            drop(held);
            let mut out = out?;
            choice.apply_limited(&mut out, 1, false, lim)?;
            #[cfg(ndelta_knobs)]
            tune::work::add("filter", &[("bytes", (2 * base_len + out.len()) as u64)]);
            return Ok(out);
        }
    }
    decode_one(base, delta, lim)
}

/// The page hash tables of a delta of [`filter::MACHO_SIGNATURE`] and its inner delta, which
/// may be any other.
pub(crate) fn signed_inner(delta: &[u8]) -> Result<(Vec<codesign::Table>, &[u8]), Error> {
    let (tables, inner) = codesign::read(delta)?;
    layers::check_inner(layers::Kind::Signed, inner)?;
    Ok((tables, inner))
}

/// The parts of a delta of [`callsite::CALL_SITES`] ([`callsite::split`]), whose inner delta may be
/// any other but the code signature filter's or another of these (those come outside it).
fn call_sites_inner(delta: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let (rows, inner) = callsite::split(delta)?;
    layers::check_inner(layers::Kind::CallSites, inner)?;
    Ok((rows, inner))
}

/// [`decode_one_into`] of a delta of [`callsite::CALL_SITES`] after its filter number.
fn decode_call_sites(base: &[u8], delta: &[u8], lim: Lim<'_>, out: &mut codec::Output, spare: &mut codec::Spare) -> Result<(), Error> {
    let (rows, inner) = call_sites_inner(delta)?;
    *out = codec::Output::plain(core::mem::take(&mut out.buf));
    decode_one_into(base, inner, lim, out, spare)?;
    callsite::fill(&mut out.buf, base, rows, lim)
}

/// The data a delta rebuilds from one earlier version.
pub(crate) fn decode_one(base: &[u8], delta: &[u8], lim: Lim<'_>) -> Result<Vec<u8>, Error> {
    decode_one_output(base, delta, lim, false).map(|out| out.buf)
}

/// [`decode_one`] with the memory `spare` kept from earlier decodes.
pub(crate) fn decode_one_with(base: &[u8], delta: &[u8], lim: Lim<'_>, spare: &mut codec::Spare) -> Result<Vec<u8>, Error> {
    let mut out = codec::Output::plain(Vec::new());
    decode_one_into(base, delta, lim, &mut out, spare)?;
    Ok(out.buf)
}

/// [`decode_one`] as an [`codec::Output`], with holes for its long base copies if `holes` (for
/// a writer, which fills them from `base`).
pub(crate) fn decode_one_output(base: &[u8], delta: &[u8], lim: Lim<'_>, holes: bool) -> Result<codec::Output, Error> {
    let mut out = codec::Output::new(holes);
    decode_one_into(base, delta, lim, &mut out, &mut codec::Spare::default())?;
    Ok(out)
}

/// [`decode_one_output`] into `out`, whose buffer the plain layouts fill (its memory reused),
/// with the memory `spare` kept from earlier decodes.
pub(crate) fn decode_one_into(
    base: &[u8],
    delta: &[u8],
    lim: Lim<'_>,
    out: &mut codec::Output,
    spare: &mut codec::Spare,
) -> Result<(), Error> {
    if history::is_layer(delta) {
        return history::decode_into(&[Version::Data(base)], delta, lim, out, spare);
    }
    if let Some(data) = decode_transform_layer(base, delta, lim, spare) {
        return data.map(|data| *out = codec::Output::plain(data));
    }
    if let Some((&filter::FILTER_BYTE, rest)) = delta.split_first() {
        let (filtering, inner) = filter::split(rest)?;
        let choice = filtering.filter;
        if choice == filter::CONTAINER_REMAPS {
            #[cfg(feature = "containers")]
            {
                let (remaps, inner) = container::split_remaps(inner)?;
                return container::decode(base, inner, lim, &remaps).map(|data| *out = codec::Output::plain(data));
            }
            #[cfg(not(feature = "containers"))]
            return Err(Error::MissingFeature("containers"));
        }
        if choice == filter::MACHO_SIGNATURE {
            let (tables, inner) = signed_inner(inner)?;
            *out = codec::Output::plain(core::mem::take(&mut out.buf));
            decode_one_into(base, inner, lim, out, spare)?;
            codesign::fill(&mut out.buf, &tables, lim.limited())?;
            return Ok(());
        }
        if choice == callsite::CALL_SITES {
            return decode_call_sites(base, inner, lim, out, spare);
        }
        if choice == filter::DEX_OFFSETS {
            let (len, used) = read_varint(inner)?;
            // A length past the address space is corrupt (32-bit targets); a 64-bit decoder reads
            // on and finds the delta truncated, whatever the length (FORMAT.md, "Errors").
            let end = usize::try_from(len).map_err(|_| Error::Corrupt)?.saturating_add(used);
            let table = inner.get(used..end).ok_or(Error::Truncated)?;
            // The remapped copy of the base (and the remap's tables while it is made).
            let hold = lim.hold(base.len())?;
            let remapped = dex::remap_from(table, base, hold.lim(0))?;
            let inner = core_inner(&inner[end..])?;
            let data = decode_one_with(&remapped, inner, hold.lim(lim.out), spare)?;
            *out = codec::Output::plain(data);
            return Ok(());
        }
        core_inner(inner)?;
        *out = codec::Output::plain(core::mem::take(&mut out.buf));
        // The filtered copy of the base and its scratch while filtering.
        {
            let hold = lim.hold(base.len())?;
            let mut filtered = base.to_vec();
            filtering.apply_limited(&mut filtered, 0, true, hold.lim(0))?;
            decode_one_into(&filtered, inner, hold.lim(lim.out), out, spare)?;
        }
        filtering.apply_limited(&mut out.buf, 1, false, lim)?;
        #[cfg(ndelta_knobs)]
        tune::work::add("filter", &[("bytes", (base.len() + out.buf.len()) as u64)]);
        return Ok(());
    }
    if delta.first() == Some(&raw::RAW_BYTE) {
        return raw::decode(base, delta, lim).map(|data| *out = codec::Output::plain(data));
    }
    if delta.first() == Some(&raw::SEGMENTED_BYTE) {
        return raw::decode_segmented(base, delta, lim).map(|data| *out = codec::Output::plain(data));
    }
    #[cfg(feature = "containers")]
    if container::is_layer(delta) {
        return container::decode(base, delta, lim, &[]).map(|data| *out = codec::Output::plain(data));
    }
    #[cfg(not(feature = "containers"))]
    if container_layer(delta) {
        return Err(Error::MissingFeature("containers"));
    }
    let delta = versioned(delta)?;
    if delta.first().is_some_and(|&b| b & 1 == 1) {
        let buf = core::mem::take(&mut out.buf);
        return decode_splice(base, delta, lim, buf).map(|data| *out = codec::Output::plain(data));
    }
    let (head, used) = read_varint(delta)?;
    let (layout, zigzag) = parse_header(head);
    trace!("layout", layout);
    let new_len = len_after(base.len(), zigzag)?;
    lim.output(new_len)?;
    #[cfg(ndelta_knobs)]
    let t0 = std::time::Instant::now();
    let body = &delta[used..];
    let _literals = if layout == LAYOUT_SEPARATED { Some(literals(body, new_len, lim)?) } else { None };
    let done = match layout {
        LAYOUT_SEGMENTED => {
            decode_segmented(base, body, new_len, core::mem::take(&mut out.buf), lim).map(|data| *out = codec::Output::plain(data))
        }
        _ => codec::decode_in(out, new_len, |o| match layout {
            LAYOUT_INLINE => codec::decode_output(base, body, new_len, 0, o, spare),
            LAYOUT_SEPARATED => codec::decode_separated_output(base, body, new_len, 0, o, spare),
            LAYOUT_FAST => fast::decode_output(base, body, new_len, 0, o),
            _ => Err(Error::Corrupt),
        }),
    };
    // Research (`NDT_SEGTIME=1`): a delta coded as one stream, as `decode_segment_output` prints its
    // segments (`SEGTIME1`).
    #[cfg(ndelta_knobs)]
    if tune::get("SEGTIME", 0) == 1 && layout != LAYOUT_SEGMENTED {
        let body = &delta[used..];
        let mode = if layout == LAYOUT_SEPARATED { read_varint(body).map_or(9, |(h, _)| h & 7) } else { 8 };
        std::eprintln!("SEGTIME1 {layout} {} {new_len} {} {mode}", body.len(), t0.elapsed().as_nanos());
    }
    done.and_then(|()| if out.len() == new_len { Ok(()) } else { Err(Error::Corrupt) })
}

/// The kind of delta `delta` is, by its first byte (test builds' [`trace`]): 1 a splice, 2 a
/// coded delta, 4 a history reference, else the byte.
#[cfg(test)]
fn tag_of(delta: &[u8]) -> u64 {
    match delta.first().copied().unwrap_or(0) {
        b if b & 1 == 1 => 1,
        b if b & 3 == 2 => 2,
        b if b & 7 == 4 => 4,
        b => u64::from(b),
    }
}

/// The data a splice delta (after its version byte) rebuilds, in `out` (emptied).
fn decode_splice(base: &[u8], delta: &[u8], lim: Lim<'_>, mut out: Vec<u8>) -> Result<Vec<u8>, Error> {
    let (prefix, removed, header, count) = splice_header(base.len(), delta)?;
    // The length the header declares against the limit first, as decoded_len reads it (a stream
    // decoder checks it before it reads on).
    let new_len = (base.len() - removed).checked_add(count).ok_or(Error::Corrupt)?;
    lim.output(new_len)?;
    let rest = delta.get(header..).ok_or(Error::Truncated)?;
    let inserted = rest.get(..count).ok_or(Error::Truncated)?;
    if rest.len() > count {
        return Err(Error::Corrupt);
    }
    // The prefix is the longest common one, and a replacement's last bytes differ (FORMAT.md,
    // "Header"); `next`, the new data's byte after the prefix, is `None` where it ends there.
    let next = inserted.first().or_else(|| base.get(prefix + removed));
    if (prefix < base.len() && next == Some(&base[prefix])) || (removed > 0 && inserted.last() == Some(&base[prefix + removed - 1])) {
        return Err(Error::Corrupt);
    }
    out.clear();
    out.reserve_exact(new_len);
    out.extend_from_slice(&base[..prefix]);
    out.extend_from_slice(inserted);
    out.extend_from_slice(&base[prefix + removed..]);
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
