//! Differential tests: libzstd's own sequences, coded by our entropy stage and block loop, must
//! give libzstd's frames byte for byte.

use alloc::vec;
use alloc::vec::Vec;
use core::ffi::c_void;

use zstd_sys as z;

use super::block::{Seq, Strategy};
use super::frame::{Blocks, Parsed};

fn set(cctx: *mut z::ZSTD_CCtx, p: z::ZSTD_cParameter, v: i32) {
    // SAFETY: a valid context; libzstd checks the parameter and value.
    let r = unsafe { z::ZSTD_CCtx_setParameter(cctx, p, v) };
    // SAFETY: a pure function of the code.
    assert_eq!(unsafe { z::ZSTD_isError(r) }, 0, "parameter {p:?} = {v}");
}

fn context(level: i32) -> *mut z::ZSTD_CCtx {
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    set(cctx, z::ZSTD_cParameter::ZSTD_c_compressionLevel, level);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_checksumFlag, 0);
    // Whole 128 KiB blocks (the pre-splitter is tested apart) and no splitting after parsing.
    set(cctx, z::ZSTD_cParameter::ZSTD_c_experimentalParam20, 1);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_experimentalParam13, 2);
    cctx
}

fn reference(src: &[u8], level: i32) -> Vec<u8> {
    let cctx = context(level);
    // SAFETY: a bound for the size.
    let mut out = vec![0u8; unsafe { z::ZSTD_compressBound(src.len()) }];
    // SAFETY: buffers of the given sizes.
    let n = unsafe { z::ZSTD_compress2(cctx, out.as_mut_ptr().cast::<c_void>(), out.len(), src.as_ptr().cast::<c_void>(), src.len()) };
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    // SAFETY: a pure function of the code.
    assert_eq!(unsafe { z::ZSTD_isError(n) }, 0);
    out.truncate(n);
    out
}

fn sequences(src: &[u8], level: i32) -> Vec<z::ZSTD_Sequence> {
    let cctx = context(level);
    // SAFETY: a pure function of the size.
    let cap = unsafe { z::ZSTD_sequenceBound(src.len()) };
    let mut seqs = vec![z::ZSTD_Sequence { offset: 0, litLength: 0, matchLength: 0, rep: 0 }; cap];
    // SAFETY: buffers of the given sizes.
    let n = unsafe { z::ZSTD_generateSequences(cctx, seqs.as_mut_ptr(), cap, src.as_ptr().cast::<c_void>(), src.len()) };
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    // SAFETY: a pure function of the code.
    assert_eq!(unsafe { z::ZSTD_isError(n) }, 0);
    seqs.truncate(n);
    seqs
}

fn strategy_of(level: i32, size: usize) -> Strategy {
    // SAFETY: a pure function of its arguments.
    let p = unsafe { z::ZSTD_getCParams(level, size as u64, 0) };
    [
        Strategy::Fast,
        Strategy::DFast,
        Strategy::Greedy,
        Strategy::Lazy,
        Strategy::Lazy2,
        Strategy::BtLazy2,
        Strategy::BtOpt,
        Strategy::BtUltra,
        Strategy::BtUltra2,
    ][p.strategy as usize - 1]
}

/// The length of the frame header at the start of `frame`.
fn header_len(frame: &[u8]) -> usize {
    let d = frame[4];
    let single = d & 0x20 != 0;
    let fcs = [usize::from(single), 2, 4, 8][usize::from(d >> 6)];
    5 + usize::from(!single) + [0, 1, 2, 4][usize::from(d & 3)] + fcs
}

/// Our frame from libzstd's sequences.
fn ours(src: &[u8], level: i32, reference: &[u8]) -> Vec<u8> {
    let generated = sequences(src, level);
    let mut out = reference[..header_len(reference)].to_vec();
    let mut blocks = Blocks::new(strategy_of(level, src.len()), false);
    blocks.presplit = false;
    let mut next = 0usize;
    let mut parse = |start: usize, size: usize, _reps: &mut [u32; 3]| {
        let mut seqs = Vec::new();
        let mut literals = Vec::new();
        let mut at = start;
        loop {
            let s = generated[next];
            next += 1;
            let ll = s.litLength as usize;
            literals.extend_from_slice(&src[at..at + ll]);
            at += ll;
            if s.matchLength == 0 {
                break;
            }
            let off_base = if s.rep != 0 { s.rep } else { s.offset + 3 };
            seqs.push(Seq { lit_len: s.litLength, off_base, match_len: s.matchLength });
            at += s.matchLength as usize;
        }
        assert_eq!(at, start + size, "block of {size} at {start}");
        Parsed { seqs, literals }
    };
    blocks.compress(src, (0, src.len()), true, &mut out, &mut parse);
    out
}

const WORDS: [&[u8]; 16] = [
    b"the ", b"delta ", b"of ", b"compression ", b"and ", b"zstd ", b"block ", b"literal ", b"match ",
    b"offset\n", b"length ", b"table ", b"huffman ", b"state ", b"frame ", b"window ",
];

/// Deterministic test data: `kind` 0 text-like, 1 binary records, 2 skewed bytes, 3 mixed.
fn sample(kind: u32, len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        match kind {
            0 => out.extend_from_slice(WORDS[(rand() % 16) as usize]),
            1 => {
                let id = (rand() % 500) as u32;
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&[(rand() % 4) as u8, 0, 0, 1]);
            }
            2 => {
                let r = rand();
                out.push((r % 7) as u8 * ((r >> 8) % 3) as u8 + b'a');
            }
            _ => {
                if rand() % 4 == 0 {
                    for _ in 0..(rand() % 64) {
                        out.push(rand() as u8);
                    }
                } else {
                    out.extend_from_slice(WORDS[(rand() % 16) as usize]);
                }
            }
        }
    }
    out.truncate(len);
    out
}

fn check(src: &[u8], level: i32) {
    let r = reference(src, level);
    let o = ours(src, level, &r);
    if o != r {
        let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
        panic!("level {level}, {} bytes: ours {} vs libzstd {} bytes, first difference at {at}", src.len(), o.len(), r.len());
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn entropy_stage_matches_libzstd() {
    for level in [1, 3, 5, 6, 8, 13, 16, 18, 19] {
        for kind in 0..4 {
            for (k, len) in [100usize, 3000, 40_000, 200_000, 600_000].into_iter().enumerate() {
                check(&sample(kind, len, k as u64 + 7), level);
            }
        }
    }
}

/// libzstd's frame of `src` with the pre-splitter on (its default).
fn reference_default(src: &[u8], level: i32) -> Vec<u8> {
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    set(cctx, z::ZSTD_cParameter::ZSTD_c_compressionLevel, level);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_checksumFlag, 0);
    // The splitter after parsing (btopt and up) is tested apart.
    set(cctx, z::ZSTD_cParameter::ZSTD_c_experimentalParam13, 2);
    // SAFETY: a bound for the size.
    let mut out = vec![0u8; unsafe { z::ZSTD_compressBound(src.len()) }];
    // SAFETY: buffers of the given sizes.
    let n = unsafe { z::ZSTD_compress2(cctx, out.as_mut_ptr().cast::<c_void>(), out.len(), src.as_ptr().cast::<c_void>(), src.len()) };
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    out.truncate(n);
    out
}

/// The blocks of `frame`: (content size, stored size with header).
fn blocks_of(frame: &[u8]) -> Vec<(usize, usize)> {
    let mut at = header_len(frame);
    let mut out = Vec::new();
    let mut state = crate::block::State::new();
    let mut content = Vec::new();
    loop {
        let h = u32::from(frame[at]) | u32::from(frame[at + 1]) << 8 | u32::from(frame[at + 2]) << 16;
        let size = (h >> 3) as usize;
        let before = content.len();
        let stored = match (h >> 1) & 3 {
            0 => {
                content.extend_from_slice(&frame[at + 3..at + 3 + size]);
                size
            }
            1 => {
                content.resize(before + size, frame[at + 3]);
                1
            }
            _ => {
                state.decode_block(&frame[at + 3..at + 3 + size], &mut content, 0, usize::MAX, crate::BLOCK_MAX).expect("libzstd's block decodes");
                size
            }
        };
        out.push((content.len() - before, 3 + stored));
        at += 3 + stored;
        if h & 1 == 1 {
            return out;
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn presplit_matches_libzstd() {
    let mut cut = 0;
    for level in [1, 2, 3, 5, 6, 8, 13, 16, 19] {
        for kind in 0..4 {
            for (k, len) in [300_000usize, 1_000_000].into_iter().enumerate() {
                // Halves of different kinds, so that there is something to split.
                let mut src = sample(kind, len / 2, k as u64 + 1);
                src.extend_from_slice(&sample((kind + 1) % 4, len / 2, k as u64 + 2));
                let frame = reference_default(&src, level);
                let strategy = strategy_of(level, src.len());
                let (mut at, mut savings) = (0usize, 0i64);
                for (size, stored) in blocks_of(&frame) {
                    let ours = super::split::block_size(&src[at..], crate::BLOCK_MAX, strategy, savings);
                    assert_eq!(ours, size, "level {level} kind {kind} len {len}: block at {at}");
                    cut += usize::from(size < crate::BLOCK_MAX && at + size < src.len());
                    savings += size as i64 - stored as i64;
                    at += size;
                }
                assert_eq!(at, src.len());
            }
        }
    }
    assert!(cut > 20, "only {cut} blocks were cut");
}

/// libzstd's parameters for `level` and a source of `size` bytes.
fn params_of(level: i32, size: usize) -> super::opt::Params {
    // SAFETY: a pure function of its arguments.
    let p = unsafe { z::ZSTD_getCParams(level, size as u64, 0) };
    super::opt::Params {
        window_log: p.windowLog,
        chain_log: p.chainLog,
        hash_log: p.hashLog,
        search_log: p.searchLog,
        min_match: p.minMatch,
        target_length: p.targetLength,
        strategy: strategy_of(level, size),
    }
}

/// libzstd's frame with every default but the checksum (off).
fn reference_plain(src: &[u8], level: i32) -> Vec<u8> {
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    set(cctx, z::ZSTD_cParameter::ZSTD_c_compressionLevel, level);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_checksumFlag, 0);
    // SAFETY: a bound for the size.
    let mut out = vec![0u8; unsafe { z::ZSTD_compressBound(src.len()) }];
    // SAFETY: buffers of the given sizes.
    let n = unsafe { z::ZSTD_compress2(cctx, out.as_mut_ptr().cast::<c_void>(), out.len(), src.as_ptr().cast::<c_void>(), src.len()) };
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    out.truncate(n);
    out
}

/// Our frame with our own parser (btopt and up), libzstd's frame header copied.
fn ours_opt(src: &[u8], level: i32, reference: &[u8]) -> Vec<u8> {
    let params = params_of(level, src.len());
    let mut out = reference[..header_len(reference)].to_vec();
    let mut ms = super::opt::MatchState::new(params);
    let mut blocks = Blocks::new(params.strategy, false);
    blocks.post_split = params.window_log >= 17;
    let mut parse = |start: usize, size: usize, reps: &mut [u32; 3]| {
        ms.enforce_max_dist(start);
        let (seqs, literals) = ms.compress_block(src, start, start + size, reps);
        Parsed { seqs, literals }
    };
    blocks.compress(src, (0, src.len()), true, &mut out, &mut parse);
    out
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn optimal_parser_matches_libzstd() {
    for level in [16, 18, 19, 20] {
        for kind in 0..4 {
            for (k, len) in [100usize, 3000, 40_000, 200_000, 600_000].into_iter().enumerate() {
                let src = sample(kind, len, k as u64 + 11);
                let r = reference_plain(&src, level);
                let o = ours_opt(&src, level, &r);
                if o != r {
                    let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
                    panic!("level {level} kind {kind}, {} bytes: ours {} vs libzstd {} bytes, first difference at {at}", src.len(), o.len(), r.len());
                }
            }
        }
    }
}

/// Real files (paths in `NDZ_FILES`, separated by `:`) at `NDZ_LEVELS` (default 19): run with
/// `--ignored`.
#[test]
#[ignore = "needs files"]
#[allow(clippy::print_stdout)]
fn files_match_libzstd() {
    let files = std::env::var("NDZ_FILES").unwrap_or_default();
    assert!(!files.is_empty(), "set NDZ_FILES=path1:path2:... to run files_match_libzstd");
    let levels = std::env::var("NDZ_LEVELS").unwrap_or_else(|_| "19".into());
    for path in files.split(':').filter(|p| !p.is_empty()) {
        let src = std::fs::read(path).expect("readable file");
        for level in levels.split(',').map(|l| l.parse::<i32>().expect("a level")) {
            let r = reference_plain(&src, level);
            let o = ours_opt(&src, level, &r);
            let blocks = blocks_of(&r).len();
            let same = o == r;
            std::println!("{path} level {level}: {} -> {} bytes, {blocks} blocks, {}", src.len(), r.len(), if same { "same" } else { "DIFFERENT" });
            if !same {
                let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
                panic!("first difference at {at} (ours {} bytes)", o.len());
            }
        }
    }
}

/// What the zstd tool writes for `src` read from a pipe at `level` with one worker thread or
/// more: the content size unknown, the checksum on.
fn reference_stream(src: &[u8], level: i32) -> Vec<u8> {
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    set(cctx, z::ZSTD_cParameter::ZSTD_c_compressionLevel, level);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_checksumFlag, 1);
    set(cctx, z::ZSTD_cParameter::ZSTD_c_nbWorkers, 2);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1 << 17];
    // The input in pieces, as read from a pipe, then the end.
    for (k, piece) in src.chunks(1 << 16).map(Some).chain(core::iter::once(None)).enumerate() {
        let (data, mode) = match piece {
            Some(p) => (p, z::ZSTD_EndDirective::ZSTD_e_continue),
            None => (&[][..], z::ZSTD_EndDirective::ZSTD_e_end),
        };
        let mut input = z::ZSTD_inBuffer { src: data.as_ptr().cast::<c_void>(), size: data.len(), pos: 0 };
        loop {
            let mut output = z::ZSTD_outBuffer { dst: buf.as_mut_ptr().cast::<c_void>(), size: buf.len(), pos: 0 };
            // SAFETY: buffers of the given sizes.
            let left = unsafe { z::ZSTD_compressStream2(cctx, &raw mut output, &raw mut input, mode) };
            // SAFETY: a pure function of the code.
            assert_eq!(unsafe { z::ZSTD_isError(left) }, 0, "piece {k}");
            out.extend_from_slice(&buf[..output.pos]);
            let done = if piece.is_some() { input.pos == input.size } else { left == 0 };
            if done {
                break;
            }
        }
    }
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    out
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn streams_match_the_zstd_tool() {
    for level in [3, 4, 16, 19, 20] {
        for kind in 0..4 {
            for (k, len) in [0usize, 5000, 700_000, 1_300_000].into_iter().enumerate() {
                let mut src = sample(kind, len / 2, k as u64 + 21);
                src.extend_from_slice(&sample((kind + 2) % 4, len - len / 2, k as u64 + 22));
                let r = reference_stream(&src, level);
                let o = super::compress_stream(&src, level, super::Libzstd::V1_5_7).expect("a supported level");
                if o != r {
                    let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
                    panic!("level {level} kind {kind}, {} bytes: ours {} vs libzstd {} bytes, first difference at {at}", src.len(), o.len(), r.len());
                }
            }
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn the_first_chunk_tells_the_level() {
    for kind in 0..4 {
        let src = sample(kind, 1_300_000, 40 + u64::from(kind));
        for level in [16, 17, 18, 19] {
            let frame = reference_stream(&src, level);
            for probe in [16, 17, 18, 19] {
                let agrees = super::stream_starts_as(&src, probe, super::Libzstd::V1_5_7, &frame);
                // Only the level that made the frame may agree (17-19 share a window, so the
                // header alone does not tell them apart).
                if probe == level {
                    assert_eq!(agrees, Some(true), "kind {kind}, level {level}");
                } else if probe != 16 && level != 16 {
                    assert_eq!(agrees, Some(false), "kind {kind}, level {level} probed as {probe}");
                }
            }
        }
    }
}

/// libzstd's multithreaded streaming with explicit parameters (window, chain, hash, search,
/// minimum match, target length, strategy).
fn reference_stream_params(src: &[u8], p: [u32; 7], v156: bool) -> Vec<u8> {
    use z::ZSTD_cParameter::*;
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    for (param, value) in [ZSTD_c_windowLog, ZSTD_c_chainLog, ZSTD_c_hashLog, ZSTD_c_searchLog, ZSTD_c_minMatch, ZSTD_c_targetLength, ZSTD_c_strategy].into_iter().zip(p) {
        set(cctx, param, value as i32);
    }
    set(cctx, ZSTD_c_checksumFlag, 1);
    set(cctx, ZSTD_c_nbWorkers, 3);
    if v156 {
        set(cctx, ZSTD_c_experimentalParam20, 1);
    }
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1 << 17];
    for piece in src.chunks(1 << 16).map(Some).chain(core::iter::once(None)) {
        let (data, mode) = match piece {
            Some(p) => (p, z::ZSTD_EndDirective::ZSTD_e_continue),
            None => (&[][..], z::ZSTD_EndDirective::ZSTD_e_end),
        };
        let mut input = z::ZSTD_inBuffer { src: data.as_ptr().cast::<c_void>(), size: data.len(), pos: 0 };
        loop {
            let mut output = z::ZSTD_outBuffer { dst: buf.as_mut_ptr().cast::<c_void>(), size: buf.len(), pos: 0 };
            // SAFETY: buffers of the given sizes.
            let left = unsafe { z::ZSTD_compressStream2(cctx, &raw mut output, &raw mut input, mode) };
            // SAFETY: a pure function of the code.
            assert_eq!(unsafe { z::ZSTD_isError(left) }, 0);
            out.extend_from_slice(&buf[..output.pos]);
            if if piece.is_some() { input.pos == input.size } else { left == 0 } {
                break;
            }
        }
    }
    // SAFETY: freeing the context made above.
    unsafe { z::ZSTD_freeCCtx(cctx) };
    out
}

#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn jobs_match_the_zstd_tool() {
    let mut src = sample(3, 1 << 20, 41);
    src.extend_from_slice(&sample(0, 1 << 20, 42));
    src.extend_from_slice(&sample(2, 1 << 19, 43));
    for p in [[17, 16, 15, 4, 3, 64, 9], [16, 15, 15, 3, 4, 32, 9], [17, 17, 16, 5, 5, 48, 7], [15, 16, 14, 4, 3, 64, 8], [10, 12, 10, 2, 7, 8, 9], [17, 16, 15, 1, 5, 0, 2], [12, 10, 11, 1, 4, 0, 2], [16, 14, 13, 1, 7, 0, 2], [16, 16, 15, 3, 4, 32, 7]] {
        // 1.5.6 is libzstd 1.5.7 without the pre-splitter only from btopt up.
        for (len, v156) in [(2 << 20, false), (src.len(), false), (src.len() - 1000, p[6] >= 7)] {
            let src = &src[..len];
            let r = reference_stream_params(src, p, v156);
            let version = if v156 { super::Libzstd::V1_5_6 } else { super::Libzstd::V1_5_7 };
            let o = super::compress_stream_params(src, p, version).expect("valid parameters");
            if o != r {
                let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
                panic!("{p:?} {version:?}, {} bytes: ours {} vs libzstd {} bytes, first difference at {at}", src.len(), o.len(), r.len());
            }
        }
    }
}

#[test]
fn jobs_on_threads_give_the_same_frame() {
    let mut src = sample(3, 1 << 20, 51);
    src.extend_from_slice(&sample(1, 3 << 19, 52));
    let params = super::opt::Params { window_log: 16, chain_log: 15, hash_log: 15, search_log: 3, min_match: 3, target_length: 64, strategy: Strategy::BtUltra2 };
    let one = super::stream_threads(&src, params, super::Libzstd::V1_5_7, (1, usize::MAX)).expect("no limit");
    let three = super::stream_threads(&src, params, super::Libzstd::V1_5_7, (3, usize::MAX)).expect("no limit");
    assert_eq!(one, three);
    assert_eq!(crate::decode(&one, src.len()).expect("our frame decodes"), src);
}

/// Our 1.5.6 frames against the zstd 1.5.6 tool (its path in `ZSTD156`) reading a pipe, at
/// small explicit parameters: run with `--ignored`.
#[test]
#[ignore = "needs the zstd 1.5.6 tool"]
fn v156_matches_zstd_1_5_6() {
    let tool = std::env::var("ZSTD156").expect("ZSTD156: path of zstd 1.5.6");
    let mut src = sample(3, 1 << 20, 61);
    src.extend_from_slice(&sample(0, 1 << 20, 62));
    src.extend_from_slice(&sample(2, 1 << 19, 63));
    for p in [[17u32, 16, 15, 1, 5, 0, 2], [12, 10, 11, 1, 4, 0, 2], [16, 14, 13, 1, 7, 0, 2], [17, 16, 15, 4, 3, 64, 9], [16, 16, 15, 3, 4, 32, 7]] {
        for len in [100_000, 700_000, src.len()] {
            let src = &src[..len];
            let arg = std::format!("--zstd=wlog={},clog={},hlog={},slog={},mml={},tlen={},strat={}", p[0], p[1], p[2], p[3], p[4], p[5], p[6]);
            let mut child = std::process::Command::new(&tool)
                .args(["-q", "-c", "-T1", &arg, "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("zstd 1.5.6 runs");
            let mut stdin = child.stdin.take().expect("a pipe");
            let input = src.to_vec();
            let writer = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input));
            let r = child.wait_with_output().expect("zstd 1.5.6 output").stdout;
            writer.join().expect("writer").expect("written");
            let o = super::compress_stream_params(src, p, super::Libzstd::V1_5_6).expect("valid parameters");
            if o != r {
                if let Ok(dir) = std::env::var("NDZ_DUMP") {
                    std::fs::write(std::format!("{dir}/ours.zst"), &o).expect("dump");
                    std::fs::write(std::format!("{dir}/theirs.zst"), &r).expect("dump");
                    std::fs::write(std::format!("{dir}/src"), src).expect("dump");
                }
                let at = o.iter().zip(&r).position(|(a, b)| a != b).unwrap_or(o.len().min(r.len()));
                panic!("{p:?}, {} bytes: ours {} vs zstd 1.5.6 {} bytes, first difference at {at}", src.len(), o.len(), r.len());
            }
        }
    }
}

/// A block of more than 0x8100 sequences (its count's high byte overlapping 0x7F00) decodes.
#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn blocks_of_many_sequences_decode() {
    let n = 33_100usize;
    let data = vec![b'a'; 1 + 3 * n];
    let mut seqs = vec![Seq { lit_len: 1, off_base: 4, match_len: 3 }];
    seqs.extend(core::iter::repeat_n(Seq { lit_len: 0, off_base: 4, match_len: 3 }, n - 1));
    let prev = super::block::BlockState::new();
    let mut next = prev.clone();
    let body = super::block::compress_block_body(b"a", &seqs, data.len(), &prev.entropy, &mut next.entropy, Strategy::BtUltra2, false)
        .expect("a compressed block");
    let mut frame = Vec::new();
    super::frame::header(&mut frame, 17, Some(data.len() as u64), false);
    frame.extend_from_slice(&(1 + (2 << 1) + ((body.len() as u32) << 3)).to_le_bytes()[..3]);
    frame.extend_from_slice(&body);
    assert_eq!(crate::decode(&frame, data.len()).expect("the frame decodes"), data);
    // libzstd agrees.
    assert_eq!(zstd::bulk::decompress(&frame, data.len()).expect("libzstd decodes"), data);
}

/// Matches that start in the last bytes of a job's prefix, which libzstd never puts in its
/// tables: the second job repeats a stretch from 5 bytes before its start.
#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn jobs_matching_the_prefix_end() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut random = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    let job = 1 << 20;
    let mut src = random(job + 3000);
    for back in [5usize, 1, 7, 3] {
        let stretch = src[job - back..job + 150].to_vec();
        src.extend_from_slice(&stretch);
        let filler = random(500);
        src.extend_from_slice(&filler);
    }
    for p in [[17u32, 16, 15, 4, 3, 64, 9], [17, 17, 16, 5, 3, 48, 7], [17, 16, 15, 1, 5, 0, 2]] {
        let r = reference_stream_params(&src, p, false);
        let o = super::compress_stream_params(&src, p, super::Libzstd::V1_5_7).expect("valid parameters");
        assert!(o == r, "{p:?}: ours {} vs libzstd {} bytes", o.len(), r.len());
    }
}

/// Short inputs (0..=16 bytes, varied and repeated, plus a short trailing job) must match
/// libzstd byte for byte when `MatchState` is skipped (`< 7` bytes).
#[test]
#[cfg_attr(miri, ignore = "calls libzstd (C) through FFI, which Miri cannot run")]
fn short_inputs_match_libzstd() {
    let varied = b"abcdefghijklmnop";
    let repeated = b"aaaaaaaaaaaaaaaa";
    for p in [
        [17u32, 16, 15, 1, 5, 0, 2],
        [12, 10, 11, 1, 4, 0, 2],
        [16, 15, 15, 3, 4, 32, 7],
        [15, 16, 14, 4, 3, 64, 8],
        [17, 16, 15, 4, 3, 64, 9],
    ] {
        for v156 in [false, true] {
            if v156 && p[6] < 7 {
                continue;
            }
            let version = if v156 { super::Libzstd::V1_5_6 } else { super::Libzstd::V1_5_7 };
            for (tag, buf) in [("varied", &varied[..]), ("repeated", &repeated[..])] {
                for len in 0..=16 {
                    let src = &buf[..len];
                    let r = reference_stream_params(src, p, v156);
                    let o = super::compress_stream_params(src, p, version).expect("valid parameters");
                    assert_eq!(o, r, "{p:?} {version:?} {tag} len={len}");
                }
            }
        }
    }
    // Supported stream levels: < 7 skips tables (0 B), >= 7 reports exact MatchState bytes.
    for level in [3, 4, 16, 17, 18, 19, 20, 21] {
        for len in 0..=6 {
            assert_eq!(super::stream_memory(len, level), Some(0), "level {level} len {len}");
        }
        assert!(super::stream_memory(7, level).expect("supported level") > 0, "level {level} len 7");
        // Verify level 3 & 4 (and 16..=21 for len <= 6, which allocate 0 B tables) against libzstd.
        let p = super::stream_params(level).expect("supported level");
        let raw = [p.window_log, p.chain_log, p.hash_log, p.search_log, p.min_match, p.target_length, p.strategy as u32];
        let max_len = if level <= 4 { 16 } else { 6 };
        for (tag, buf) in [("varied", &varied[..]), ("repeated", &repeated[..])] {
            for len in 0..=max_len {
                let src = &buf[..len];
                let r = reference_stream_params(src, raw, false);
                let o = super::compress_stream(src, level, super::Libzstd::V1_5_7).expect("supported level");
                assert_eq!(o, r, "level {level} {tag} len={len}");
            }
        }
    }
    assert_eq!(super::stream_memory(100, 1), None);
    // Trailing short job after a full 1 MiB job (end - begin < 7 skips MatchState).
    let job = 1 << 20;
    let base = sample(3, job + 12, 77);
    for p in [[17u32, 16, 15, 4, 3, 64, 9], [17, 16, 15, 1, 5, 0, 2]] {
        for tail in 1..=10 {
            let src = &base[..job + tail];
            let r = reference_stream_params(src, p, false);
            let o = super::compress_stream_params(src, p, super::Libzstd::V1_5_7).expect("valid parameters");
            assert_eq!(o, r, "{p:?} trailing tail={tail}");
        }
    }
}

/// On one thread a frame past the limit is given up (`None`); at a limit of its size it is the
/// frame of [`super::compress_stream`].
#[test]
fn limited_streams_stop_past_the_limit() {
    let v = super::Libzstd::V1_5_7;
    let src = sample(3, 3 << 20, 5);
    let frame = super::compress_stream(&src, 3, v).expect("supported level");
    assert_eq!(super::compress_stream_threads(&src, 3, v, (1, frame.len())).as_deref(), Some(&frame[..]));
    assert_eq!(super::compress_stream_threads(&src, 3, v, (1, frame.len() - 1)), None);
    assert_eq!(super::compress_stream_threads(&src, 3, v, (3, usize::MAX)).as_deref(), Some(&frame[..]));
}
