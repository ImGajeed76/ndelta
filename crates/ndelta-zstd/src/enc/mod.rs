//! Compression that reproduces libzstd 1.5.7's frames byte for byte: what ndelta needs to
//! rebuild a `.zst` file from its content.

// The arithmetic follows libzstd's mixed signed and unsigned integers, whose wrapping and
// truncation the frames depend on.
#![allow(clippy::cast_sign_loss, clippy::cast_possible_wrap, clippy::needless_range_loop)]

pub(crate) mod block;
pub(crate) mod dfast;
pub(crate) mod fse;
pub(crate) mod huf;

use alloc::vec::Vec;

/// A bit writer, least significant bit first, as zstd's streams are written.
pub(crate) struct Bits {
    acc: u64,
    n: u32,
    bytes: Vec<u8>,
}

impl Bits {
    pub(crate) fn new() -> Self {
        Self { acc: 0, n: 0, bytes: Vec::new() }
    }

    /// Adds the low `n` bits of `value` (at most 32 at a time beyond what is pending).
    #[inline]
    pub(crate) fn add(&mut self, value: u64, n: u32) {
        if n == 0 {
            return;
        }
        let value = if n >= 64 { value } else { value & ((1u64 << n) - 1) };
        if self.n + n > 64 {
            self.flush_bytes();
        }
        self.acc |= value << self.n;
        self.n += n;
        if self.n >= 56 {
            self.flush_bytes();
        }
    }

    #[inline]
    #[allow(clippy::disallowed_methods)] // a block's bit writer: one block (128 KiB at most)
    fn flush_bytes(&mut self) {
        while self.n >= 8 {
            self.bytes.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Ends a backward-read stream: a one bit marks where it starts.
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.add(1, 1);
        self.finish_plain(out);
    }

    /// Writes the bits, the last byte partly.
    #[allow(clippy::disallowed_methods)] // a block's bit writer: one block (128 KiB at most)
    pub(crate) fn finish_plain(mut self, out: &mut Vec<u8>) {
        self.flush_bytes();
        if self.n > 0 {
            self.bytes.push(self.acc as u8);
        }
        out.extend_from_slice(&self.bytes);
    }
}

/// Counts the bytes of `src` (symbols up to `max`): returns the largest count and lowers
/// `max` to the largest symbol present (libzstd's `HIST_count`). Symbols are below `N`
/// (taken modulo `N`, a no-op).
pub(crate) fn histogram<const N: usize>(count: &mut [u32; N], max: &mut u32, src: &[u8]) -> u32 {
    count[..=*max as usize].fill(0);
    if src.is_empty() {
        *max = 0;
        return 0;
    }
    for &b in src {
        count[usize::from(b) % N] += 1;
    }
    while count[*max as usize % N] == 0 {
        *max -= 1;
    }
    count[..=*max as usize].iter().copied().max().unwrap_or(0)
}

pub(crate) mod frame;
pub(crate) mod opt;
pub(crate) mod postsplit;
pub(crate) mod split;

// The differential tests call libzstd through its C interface.
#[cfg(test)]
#[allow(unsafe_code)]
mod tests;

use block::Strategy;
use frame::{Blocks, Parsed};
use opt::{MatchState, Params};

/// libzstd's parameters for `level` when the source size is unknown, for the levels whose
/// parsers are here (3 and 4: dfast; 16 to 21: btopt and up, without long-distance
/// matching).
fn stream_params(level: i32) -> Option<Params> {
    let (window_log, chain_log, hash_log, search_log, min_match, target_length, strategy) = match level {
        3 => (21, 16, 17, 1, 5, 0, Strategy::DFast),
        4 => (21, 18, 18, 1, 5, 0, Strategy::DFast),
        16 => (22, 22, 22, 5, 5, 48, Strategy::BtOpt),
        17 => (23, 23, 22, 5, 4, 64, Strategy::BtOpt),
        18 => (23, 23, 22, 6, 3, 64, Strategy::BtUltra),
        19 => (23, 24, 22, 7, 3, 256, Strategy::BtUltra2),
        20 => (25, 25, 23, 7, 3, 256, Strategy::BtUltra2),
        21 => (26, 26, 24, 7, 3, 512, Strategy::BtUltra2),
        _ => return None,
    };
    Some(Params { window_log, chain_log, hash_log, search_log, min_match, target_length, strategy })
}

/// Bytes a job of libzstd's multithreaded compression takes.
fn job_size(p: &Params) -> usize {
    1 << (p.window_log + 2).clamp(20, 30)
}

/// Bytes of the previous job each job after the first starts from (libzstd's overlap: the
/// whole window for btultra2, half of it for btopt and btultra, a quarter for btlazy2 and
/// lazy2, an eighth for the others).
fn overlap(p: &Params) -> usize {
    let overlap_log = match p.strategy {
        Strategy::BtUltra2 => 9,
        Strategy::BtUltra | Strategy::BtOpt => 8,
        Strategy::BtLazy2 | Strategy::Lazy2 => 7,
        _ => 6,
    };
    1 << (p.window_log - (9 - overlap_log))
}

/// One job of libzstd's multithreaded compression: `src[begin..end]` after the prefix
/// `src[prefix..begin]`, in chunks of 512 KiB; its blocks (the last one marked if `last`)
/// appended to `out`. The first job's savings count the frame header (`header`
/// bytes); the others' a header of their own that is written over. Chunks starting at or
/// after `until` are left out (for [`stream_starts_as`]), and those after `out` holds more than
/// `limit` bytes. `None` where `out` could not hold a block (found when the job ends).
#[must_use]
fn compress_job(src: &[u8], (prefix, begin, end, last): (usize, usize, usize, bool), params: Params, version: Libzstd, header: usize, out: &mut Vec<u8>, (until, limit): (usize, usize)) -> Option<()> {
    const CHUNK: usize = 4 << 17;
    if begin >= end.min(until) {
        return Some(());
    }
    // Blocks shorter than 7 bytes are never parsed (`Blocks::compress` writes them raw): no
    // tables for them.
    if end - begin < 7 {
        return frame::emit(out, None, &src[begin..end], last);
    }
    let mut ms = MatchState::new(params);
    ms.v156 = version == Libzstd::V1_5_6;
    let mut blocks = Blocks::new(params.strategy, false);
    blocks.post_split = params.strategy >= Strategy::BtOpt && params.window_log >= 17;
    blocks.presplit = version == Libzstd::V1_5_7;
    blocks.block_max = crate::BLOCK_MAX.min(1 << params.window_log);
    let produced_header = if begin == 0 {
        header
    } else {
        ms.load_prefix(src, prefix, begin);
        blocks.state.reps = [0; 3];
        // The job's own header: its size known, no checksum.
        let mut own = Vec::new();
        frame::header(&mut own, params.window_log, Some((end - begin) as u64), false);
        own.len()
    };
    let mut parse = |start: usize, size: usize, reps: &mut [u32; 3]| {
        ms.enforce_max_dist(start);
        let (seqs, literals) = ms.compress_block(src, start, start + size, reps);
        Parsed { seqs, literals }
    };
    let (mut consumed, mut produced) = (0i64, produced_header as i64);
    let mut at = begin;
    while at < end.min(until) && out.len() <= limit {
        let chunk_end = (at + CHUNK).min(end);
        // Each chunk starts from the bytes saved so far, frame header included.
        blocks.savings = consumed - produced;
        let before = out.len();
        blocks.compress(src, (at, chunk_end), last && chunk_end == end, out, &mut parse);
        consumed += (chunk_end - at) as i64;
        produced += (out.len() - before) as i64;
        at = chunk_end;
    }
    (!blocks.short).then_some(())
}

/// Which libzstd's choices to reproduce: they differ between releases (later ones may be added,
/// so a match on it needs a `_` arm):
///
/// ```compile_fail,E0004
/// fn name(v: ndelta_zstd::Libzstd) -> &'static str {
///     match v {
///         ndelta_zstd::Libzstd::V1_5_6 => "1.5.6",
///         ndelta_zstd::Libzstd::V1_5_7 => "1.5.7",
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Libzstd {
    /// 1.5.6 (March 2024): as 1.5.7 for the levels here, without the pre-splitter.
    V1_5_6,
    /// 1.5.7 (February 2025).
    V1_5_7,
}

/// The bytes the match tables of [`compress_stream`] at `level` take for `plain_len` bytes of
/// input (none below 7 bytes, which are written raw): what of its memory the level sets; `None`
/// for levels it does not make.
#[must_use]
pub fn stream_memory(plain_len: usize, level: i32) -> Option<usize> {
    let params = stream_params(level)?;
    Some(if plain_len < 7 { 0 } else { MatchState::memory(params) })
}

/// The frame `zstd -<level> -T<threads>` (libzstd `version`) writes for `src` read from a
/// pipe (content size unknown, checksum on), byte for byte; `None` for levels other than 3,
/// 4 and 16 to 21, and for a frame that cannot be held (past what a `Vec` holds, or memory).
#[must_use]
pub fn compress_stream(src: &[u8], level: i32, version: Libzstd) -> Option<Vec<u8>> {
    stream(src, stream_params(level)?, version)
}

/// [`compress_stream`] with libzstd's parameters given (window, chain, hash and search logs,
/// minimum match, target length, strategy 2 or 7 to 9) as `zstd --zstd=...` sets them: for
/// differential fuzzing with small tables (research builds: `--cfg ndelta_research`; and this
/// crate's tests).
#[cfg(any(test, ndelta_research))]
#[doc(hidden)]
#[must_use]
pub fn compress_stream_params(src: &[u8], p: [u32; 7], version: Libzstd) -> Option<Vec<u8>> {
    let strategy = match p[6] {
        2 => Strategy::DFast,
        7 => Strategy::BtOpt,
        8 => Strategy::BtUltra,
        9 => Strategy::BtUltra2,
        _ => return None,
    };
    let [window_log, chain_log, hash_log, search_log, min_match, target_length, _] = p;
    if !(10..=27).contains(&window_log) || !(6..=28).contains(&chain_log) || !(6..=28).contains(&hash_log) || !(1..=26).contains(&search_log) || !(3..=7).contains(&min_match) {
        return None;
    }
    stream(src, Params { window_log, chain_log, hash_log, search_log, min_match, target_length, strategy }, version)
}

fn stream(src: &[u8], params: Params, version: Libzstd) -> Option<Vec<u8>> {
    stream_threads(src, params, version, (1, usize::MAX))
}

/// [`compress_stream`] on up to `threads` threads, one job each (the frame is the same; one
/// without `std`); `None` also for a frame of more than `limit` bytes, given up on one thread
/// as soon as it is past them (or as soon as it cannot be held).
#[must_use]
pub fn compress_stream_threads(src: &[u8], level: i32, version: Libzstd, (threads, limit): (usize, usize)) -> Option<Vec<u8>> {
    stream_threads(src, stream_params(level)?, version, (threads, limit))
}

/// A zstd frame of `src` whose matches may reach into `prefix` (as `zstd --patch-from`
/// writes: the prefix is raw content before the frame, not a dictionary with an ID), with
/// libzstd's parser at `level` (16 to 21) and a window covering both; its content size given,
/// no checksum. [`crate::decode_after`] decodes it. `None` for other levels, when the two
/// need a window above 1 GiB, or for a frame that cannot be held.
#[must_use]
#[allow(clippy::disallowed_methods)] // the prefix and the input held, copied (`compress_after`'s documented use)
pub fn compress_after(prefix: &[u8], src: &[u8], level: i32) -> Option<Vec<u8>> {
    let mut params = stream_params(level).filter(|p| p.strategy >= Strategy::BtOpt)?;
    let max_log: u32 = if usize::BITS <= 32 { 27 } else { 30 };
    let total = prefix.len().checked_add(src.len())?;
    if total > 1usize << max_log {
        return None;
    }
    let need = total.max(1).next_power_of_two().trailing_zeros().max(10);
    if need > max_log {
        return None;
    }
    if need > params.window_log {
        // The tables grow with the window, as libzstd sizes them for a long prefix.
        let grow = need - params.window_log;
        params.window_log = need;
        params.chain_log = (params.chain_log + grow).min(max_log);
        params.hash_log = (params.hash_log + grow).min(max_log);
    }
    let mut concat = Vec::with_capacity(total);
    concat.extend_from_slice(prefix);
    concat.extend_from_slice(src);
    let mut out = Vec::with_capacity((src.len() / 3 + 64).min(1 << 20));
    frame::header(&mut out, params.window_log, Some(src.len() as u64), false);
    if src.is_empty() {
        out.extend_from_slice(&[1, 0, 0]);
        return Some(out);
    }
    compress_job(&concat, (0, prefix.len(), total, true), params, Libzstd::V1_5_7, 0, &mut out, (usize::MAX, usize::MAX))?;
    Some(out)
}

/// The jobs of `src`: (prefix start, start, end, last).
#[allow(clippy::disallowed_methods)] // one entry a job (512 KiB to 2 MiB of input each)
fn jobs(src: &[u8], params: &Params) -> Vec<(usize, usize, usize, bool)> {
    let job = job_size(params);
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let end = (start + job).min(src.len());
        if start > 0 && start == end {
            break;
        }
        let prefix = if start == 0 { 0 } else { job.min(overlap(params)) };
        // A full job is made while the input still streams in: not the last one.
        let last = end == src.len() && end - start < job;
        out.push((start - prefix, start, end, last));
        if last {
            break;
        }
        start = end;
    }
    out
}

#[allow(clippy::disallowed_methods)] // the frame within the room reserved exactly (`try_reserve_exact`) or written through `put`
fn stream_threads(src: &[u8], params: Params, version: Libzstd, (threads, limit): (usize, usize)) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((src.len() / 3 + 64).min(1 << 20).min(limit.saturating_add(16)));
    // With nothing read before the end, the size is known: zero.
    frame::header(&mut out, params.window_log, if src.is_empty() { Some(0) } else { None }, true);
    let header = out.len();
    if header > limit {
        return None;
    }
    let jobs = jobs(src, &params);
    if threads > 1 {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let total = AtomicUsize::new(header);
        // A part that could not grow (its blocks cut short): no frame.
        let short = core::sync::atomic::AtomicBool::new(false);
        let parts = run_jobs(&jobs, threads, |&job| {
            let used = total.load(Relaxed);
            if used > limit {
                return Vec::new();
            }
            let mut part = Vec::new();
            if compress_job(src, job, params, version, header, &mut part, (usize::MAX, limit - used)).is_none() {
                short.store(true, Relaxed);
            }
            total.fetch_add(part.len(), Relaxed);
            part
        });
        let total = total.load(Relaxed);
        if total > limit || short.load(Relaxed) {
            return None;
        }
        out.try_reserve_exact(total.saturating_add(7).saturating_sub(out.len())).ok()?;
        for part in parts {
            if out.len().saturating_add(part.len()) > limit {
                return None;
            }
            out.extend_from_slice(&part);
        }
    } else {
        // One job after the other straight into the frame: the same bytes.
        for &job in &jobs {
            compress_job(src, job, params, version, header, &mut out, (usize::MAX, limit))?;
            if out.len() > limit {
                return None;
            }
        }
    }
    if src.is_empty() || !jobs.last().is_some_and(|j| j.3) {
        // Input of whole jobs ends with an empty last block, as does empty input.
        frame::put(&mut out, &[1, 0, 0])?;
    }
    frame::put(&mut out, &(crate::xxh64(src, 0) as u32).to_le_bytes())?;
    (out.len() <= limit).then_some(out)
}

/// Whether [`compress_stream`] of `src` at `level` (libzstd `version`) starts with the bytes
/// `frame` starts with, as far as its first 512 KiB of input go: a cheap test before making
/// the whole frame (a level or release that does not write `frame` almost always shows in its
/// first blocks). `None` for levels [`compress_stream`] does not make (or where its first
/// blocks cannot be held).
#[must_use]
pub fn stream_starts_as(src: &[u8], level: i32, version: Libzstd, frame: &[u8]) -> Option<bool> {
    let params = stream_params(level)?;
    let mut out = Vec::new();
    frame::header(&mut out, params.window_log, if src.is_empty() { Some(0) } else { None }, true);
    let header = out.len();
    let &first = jobs(src, &params).first()?;
    compress_job(src, first, params, version, header, &mut out, (1, usize::MAX))?;
    Some(frame.get(..out.len()) == Some(&out[..]))
}

/// `f` of each job, in order, on up to `threads` threads.
#[cfg(feature = "std")]
#[allow(clippy::disallowed_methods)] // one entry a job (512 KiB to 2 MiB of input each)
fn run_jobs<J: Sync, F: Fn(&J) -> Vec<u8> + Sync>(jobs: &[J], threads: usize, f: F) -> Vec<Vec<u8>> {
    use core::sync::atomic::{AtomicUsize, Ordering};
    let threads = threads.clamp(1, jobs.len().max(1));
    // WebAssembly without atomics has no threads (spawning one panics): the jobs one by one, the
    // same.
    if threads == 1 || cfg!(all(target_family = "wasm", not(target_feature = "atomics"))) {
        return jobs.iter().map(&f).collect();
    }
    let next = AtomicUsize::new(0);
    // Each part in its job's slot (no sort by job afterwards: less code).
    let done: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(alloc::vec![Vec::new(); jobs.len()]);
    let work = || {
        loop {
            let k = next.fetch_add(1, Ordering::Relaxed);
            let Some(job) = jobs.get(k) else { break };
            let part = f(job);
            if let Some(slot) = done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(k) {
                *slot = part;
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..threads {
            // A thread the system does not start: this one works beside those running.
            if std::thread::Builder::new().spawn_scoped(scope, work).is_err() {
                work();
                break;
            }
        }
    });
    done.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(feature = "std"))]
fn run_jobs<J, F: Fn(&J) -> Vec<u8>>(jobs: &[J], _: usize, f: F) -> Vec<Vec<u8>> {
    jobs.iter().map(f).collect()
}
