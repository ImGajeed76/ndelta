//! Thread counts far past the machine's (`Options::threads`, `DecodeOptions::threads`) are
//! bounded by the work there is: every call returns, no thread-creation panic, and the delta is
//! the same as on one thread.

#![cfg(feature = "std")]

use ndelta::{DecodeOptions, Limits, Options};

/// Counts that no machine runs at once.
const HUGE: [usize; 2] = [100_000, usize::MAX];

// One case at a time: the large ones take some hundred MB each.
static CASE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn binary(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}

fn edits(base: &[u8], stride: usize) -> Vec<u8> {
    let mut new = base.to_vec();
    for at in (127..new.len()).step_by(stride) {
        new[at] ^= 0x5a;
    }
    new
}

/// In memory: the delta at each huge count equals the one-thread delta, and decodes back on
/// one thread and on huge counts.
fn in_memory(name: &str, base: &[u8], new: &[u8], options: Options) {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let reference = ndelta::encode_with(base, new, options.threads(1));
    for threads in HUGE {
        let delta = ndelta::encode_with(base, new, options.threads(threads));
        assert!(delta == reference, "{name}: encode at {threads} threads differs");
        let back = ndelta::decode_with(base, &delta, DecodeOptions::new().threads(threads)).expect("decode");
        assert!(back == new, "{name}: decode at {threads} threads");
    }
}

/// Streamed: the same for `encode_stream` and `decode_stream`.
fn streamed(name: &str, base: &[u8], new: &[u8], options: Options) {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let stream = |options: Options| {
        let mut delta = Vec::new();
        let written = ndelta::encode_stream(base, new, new.len() as u64, &mut delta, options).expect("encode_stream");
        assert_eq!(written, delta.len() as u64);
        delta
    };
    let reference = stream(options.threads(1));
    for threads in HUGE {
        let delta = stream(options.threads(threads));
        assert!(delta == reference, "{name}: encode_stream at {threads} threads differs");
        let mut back = Vec::new();
        ndelta::decode_stream(base, &delta[..], &mut back, DecodeOptions::new().threads(threads)).expect("decode_stream");
        assert!(back == new, "{name}: decode_stream at {threads} threads");
    }
}

#[test]
fn small_input() {
    let base = binary(20_000, 7);
    let new = edits(&base, 1000);
    for level in [0, 1, 3] {
        in_memory(&format!("small level {level}"), &base, &new, Options::level(level));
        streamed(&format!("small streamed level {level}"), &base, &new, Options::level(level));
    }
}

#[test]
fn segmented_input() {
    // Binary data of several segments at every level that segments it.
    let base = binary(6 << 20, 11);
    let new = edits(&base, 4096);
    for level in [0, 1, 3] {
        in_memory(&format!("segmented level {level}"), &base, &new, Options::level(level));
    }
}

#[test]
fn stream_segments() {
    // 64 KiB segments: the stream encoder's rounds and workers.
    let limits = Limits::new().stream_segment_log(16);
    let base = binary(1 << 20, 13);
    let new = edits(&base, 3000);
    streamed("stream segments", &base, &new, Options::level(1).limits(limits));
}

#[test]
fn stream_located_window() {
    // A base larger than the window: the stream encoder places windows by its locator.
    let limits = Limits::new().stream_segment_log(16).stream_window(Some(1 << 20));
    let base = binary(3 << 20, 17);
    let mut new = edits(&base[1 << 20..], 3000);
    new.extend_from_slice(&base[..1 << 19]);
    streamed("stream located", &base, &new, Options::level(1).limits(limits));
}

#[test]
fn parallel_index_fill() {
    // Enough base positions (level 4 indexes every one) that the hash index is filled in
    // parallel rounds, whose shares are cut by the thread count.
    let base = binary(40 << 20, 19);
    let new = edits(&base, 1 << 16);
    in_memory("parallel index", &base, &new, Options::level(4));
}

#[cfg(feature = "containers")]
#[test]
fn deflate_streams() {
    // Gzip streams whose rebuild runs in pieces cut by the thread count, as zlib writes them and
    // following the base's (levels 2 and 3), at least 1 MiB of plain text each.
    use ndelta_deflate::zlib::{Settings, Tool};
    let words = ["delta", "base", "stream", "copy", "field", "record", "page", "word"];
    let mut state = 3u32;
    let mut old = Vec::new();
    while old.len() < 3_000_000 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        old.extend_from_slice(words[(state >> 16) as usize % words.len()].as_bytes());
        old.push(if state.is_multiple_of(7) { b'\n' } else { b' ' });
    }
    let mut new = old.clone();
    for k in 0..40 {
        let at = 1000 + k * 70_000;
        new.splice(at..at, b"inserted words here".iter().copied());
        new[at + 30_000] = b'#';
    }
    let gzip = |plain: &[u8]| {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, Settings { level: 9, tool: Tool::Zlib, ..Settings::default() }));
        out.extend_from_slice(&[0; 8]);
        out
    };
    let (base, target) = (gzip(&old), gzip(&new));
    for level in [2, 3] {
        in_memory(&format!("gzip level {level}"), &base, &target, Options::level(level));
    }
}
