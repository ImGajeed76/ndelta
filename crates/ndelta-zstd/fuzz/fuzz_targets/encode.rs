//! Our frames equal libzstd's: arbitrary input compressed as the zstd tool reading a pipe would
//! (one worker thread or more), with small explicit parameters from the first eight bytes.
#![no_main]
#![allow(unsafe_code)]

use core::ffi::c_void;

use libfuzzer_sys::fuzz_target;
use zstd_sys as z;

fn set(cctx: *mut z::ZSTD_CCtx, p: z::ZSTD_cParameter, v: u32) {
    // SAFETY: a valid context; libzstd checks the value.
    let r = unsafe { z::ZSTD_CCtx_setParameter(cctx, p, v as i32) };
    // SAFETY: a pure function of the code.
    assert_eq!(unsafe { z::ZSTD_isError(r) }, 0, "{p:?} = {v}");
}

fn reference(src: &[u8], p: [u32; 7], v156: bool) -> Vec<u8> {
    use z::ZSTD_cParameter::*;
    // SAFETY: allocating a context.
    let cctx = unsafe { z::ZSTD_createCCtx() };
    for (param, value) in [ZSTD_c_windowLog, ZSTD_c_chainLog, ZSTD_c_hashLog, ZSTD_c_searchLog, ZSTD_c_minMatch, ZSTD_c_targetLength, ZSTD_c_strategy].into_iter().zip(p) {
        set(cctx, param, value);
    }
    set(cctx, ZSTD_c_checksumFlag, 1);
    set(cctx, ZSTD_c_nbWorkers, 1);
    if v156 {
        // 1.5.6 had no pre-splitter.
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

fuzz_target!(|data: &[u8]| {
    let Some((h, src)) = data.split_first_chunk::<8>() else {
        return;
    };
    let h = h.map(u32::from);
    const TARGETS: [u32; 8] = [0, 1, 3, 8, 32, 64, 256, 999];
    let p = [10 + h[0] % 8, 6 + h[1] % 12, 6 + h[2] % 12, 1 + h[3] % 6, 3 + h[4] % 5, TARGETS[(h[5] % 8) as usize], [2, 7, 8, 9][(h[6] % 4) as usize]];
    // libzstd 1.5.7 without the pre-splitter is 1.5.6 only from btopt up.
    let v156 = h[7] & 1 != 0 && p[6] >= 7;
    let version = if v156 { ndelta_zstd::Libzstd::V1_5_6 } else { ndelta_zstd::Libzstd::V1_5_7 };
    let Some(ours) = ndelta_zstd::compress_stream_params(src, p, version) else {
        return;
    };
    let theirs = reference(src, p, v156);
    if ours != theirs {
        let at = ours.iter().zip(&theirs).position(|(a, b)| a != b).unwrap_or(ours.len().min(theirs.len()));
        panic!("params {p:?} {version:?}, {} bytes: ours {} vs libzstd {}, first difference at {at}", src.len(), ours.len(), theirs.len());
    }
});
