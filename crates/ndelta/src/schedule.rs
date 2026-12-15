//! Decode scheduling: threads for a delta's segments from the model of its decoding work, and
//! the options a decode runs under on this thread (threads, memory, read-ahead).

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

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

/// Saturating weighted sum of `(weight, count)` pairs plus `base`, divided by 1000.
#[inline(never)]
fn weighted(terms: &[(u64, u64)], base: u64) -> u64 {
    terms.iter().fold(base, |acc, &(w, n)| acc.saturating_add(w.saturating_mul(n))) / 1000
}

/// About how long one core takes to decode a segment of `len` bytes coded as `body` in
/// `layout`, in nanoseconds: by bytes rebuilt and bytes of coded body, whose costs differ by how
/// the body is coded.
#[inline(never)]
pub(crate) fn segment_work(layout: u64, body: &[u8], len: usize) -> u64 {
    let (per_byte, per_coded) = match layout {
        // The approximate form codes its literals apart (rANS, decoded before the operations):
        // they cost little next to the operations' bytes and the bytes they copy. Research:
        // `NDT_LITWORK=0` charges them as before.
        LAYOUT_FAST => match fast::approx_literals(body).filter(|_| tune::get("LITWORK", 1) == 1) {
            Some((literals, coded)) if literals <= len && coded <= body.len() => {
                return weighted(
                    &[
                        (FAST_WORK, (len - literals) as u64),
                        (FAST_CODED_WORK, (body.len() - coded) as u64),
                        (FAST_LITERAL_WORK, literals as u64),
                    ],
                    0,
                );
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
    weighted(&[(per_byte, len as u64), (per_coded, body.len() as u64)], 0)
}

/// About how long one core takes to decode a segment of `len` bytes coded as `body` in `layout`
/// (nanoseconds, the start of a decode apart: [`decode_time`]), for the encoder's choices
/// ([`delta_work`]): fitted to whole decodes, with costs per segment and per table the header
/// fits, the fast layout's literals coded with the base's words, and the separated layout's
/// literals apart from its operations. [`segment_work`] stays what decoding threads are counted
/// from. Research: `NDT_SEGTIME=0` takes [`segment_work`].
#[inline(never)]
pub(crate) fn segment_time(layout: u64, body: &[u8], len: usize) -> u64 {
    if tune::get("SEGTIME", 1) == 0 {
        return segment_work(layout, body, len);
    }
    let len64 = len as u64;
    match layout {
        LAYOUT_FAST => match fast::form(body) {
            Some(fast::Form::Plain { words, fitted }) => {
                let [per_byte, per_coded, word_tables, per_table, segment] = FAST_TIME;
                weighted(
                    &[(per_byte, len64), (per_coded, body.len() as u64), (word_tables, u64::from(words)), (per_table, fitted as u64)],
                    segment,
                )
            }
            Some(fast::Form::Second) => {
                let [per_byte, per_coded, segment] = FAST2_TIME;
                weighted(&[(per_byte, len64), (per_coded, body.len() as u64)], segment)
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
                weighted(&[(per_byte, len64), (per_op, ops), (per_literal, literals as u64)], segment)
            }
            Some((mode, literals, used)) if !mode.approximates() && !mode.inline() => {
                let [per_byte, per_op, per_coded, per_block, segment] = SEPARATED_TIME;
                let literals = usize::try_from(literals).unwrap_or(usize::MAX).min(len);
                let ops = body.len().saturating_sub(literals) as u64;
                let coded = rans::coded_symbols(body, used, literals);
                let blocks = coded.div_ceil(rans::BLOCK) as u64;
                weighted(&[(per_byte, len64), (per_op, ops), (per_coded, coded as u64), (per_block, blocks)], segment)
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
#[inline(never)]
pub(crate) fn delta_work(delta: &[u8], base_len: usize, new_len: usize) -> u64 {
    kernel_work(new_len).saturating_add(layout_work(delta, base_len, new_len))
}

/// The kernel's work for `new_len` bytes of output, nanoseconds ([`encode::KERNEL_FRESH_COST`],
/// all of it in fresh memory, at 4.5 cycles a nanosecond). Research: `NDT_KWORK` (picoseconds a byte; 0: none).
fn kernel_work(new_len: usize) -> u64 {
    let per_byte = tune::get("KWORK", encode::KERNEL_FRESH_COST * 1000 * 2 / 9 / 16) as u64;
    per_byte.saturating_mul(new_len as u64) / 1000
}

/// [`delta_work`] without the kernel's.
fn layout_work(delta: &[u8], base_len: usize, new_len: usize) -> u64 {
    let unknown = FAST_WORK.saturating_mul(new_len as u64) / 1000;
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
        parts
            .iter()
            .fold(0u64, |acc, &(_, layout, body, units)| acc.saturating_add(segment_time(layout, body, units.saturating_mul(segment))))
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
    pub(crate) static DECODE_AHEAD_ASKED: core::cell::Cell<usize> = const { core::cell::Cell::new(DECODE_AHEAD) };
}

/// [`asked`] where nothing was asked: threads by the work, 1 GiB for xz threads.
const ASKED_DEFAULT: u64 = (XZ_MEMORY_MIB as u64) << 32;

/// [`limits::XZ_MEMORY`] in MiB.
#[allow(clippy::cast_possible_truncation)] // 1024
pub(crate) const XZ_MEMORY_MIB: u32 = (limits::XZ_MEMORY >> 20) as u32;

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
pub(crate) const DECODE_AHEAD: usize = 64 << 20;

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
pub(crate) struct AheadScope(pub(crate) usize);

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

/// The encoder's measure of how many segments decode on one thread: up to it, coding them as one
/// stream is taken to give up no decoding thread. True of fast-layout segments; [`decode_threads`]
/// gives slower ones (approximate copies) a thread each.
pub(crate) const SEGMENTS_PER_THREAD: usize = 8;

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
            #[allow(clippy::disallowed_methods)] // one a buffer given back: at most one a thread
            self.0.lock().push(buffer);
        }
    }
}
