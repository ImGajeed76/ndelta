//! C ABI bindings for `ndelta`.
//!
//! Every `extern "C"` entry point validates pointers, catches panics with
//! `std::panic::catch_unwind`, and translates `ndelta::Error` into `NdeltaError`
//! status codes with thread-local detail.
//!
//! # Safety
//!
//! All `extern "C"` functions follow the pointer, alignment, initialization,
//! lifetime, aliasing, and ownership contracts documented in `include/ndelta.h`.
//! Callers must pass valid pointers (or NULL where explicitly permitted, such as
//! zero-length byte spans or optional options handles) and free returned handles
//! and buffers with their matching `ndelta_*_free` functions.

// The parent repository's clippy.toml restricts Vec::with_capacity/push inside
// the core `ndelta` library; this C FFI crate only constructs small descriptor
// Vecs for C caller arrays, Info.features, and aliasing-copy guards.
#![allow(
    unsafe_code,
    clippy::disallowed_methods,
    clippy::missing_safety_doc
)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{self, AssertUnwindSafe};
use std::ptr;
use std::slice;

use ndelta::{Chain, DecodeOptions, Decoder, Encoder, Error, Info, Limits, Options, Version};

const VERSION_BYTES: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
const VERSION_CSTR: &CStr = match CStr::from_bytes_with_nul(VERSION_BYTES) {
    Ok(s) => s,
    Err(_) => panic!("CARGO_PKG_VERSION must not contain interior NUL bytes"),
};
const EMPTY_CSTR: &CStr = c"";

/// Fixed-width 32-bit C status codes matching `ndelta_error_t` in `include/ndelta.h`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NdeltaError {
    Ok = 0,
    Truncated = 1,
    Corrupt = 2,
    TooLarge = 3,
    UnsupportedVersion = 4,
    MissingFeature = 5,
    NeedsEarlier = 6,
    Mismatch = 7,
    InvalidArgument = 8,
    Panic = 9,
    Other = 10,
}

/// Owned byte buffer matching `ndelta_buf_t` in `include/ndelta.h`.
#[repr(C)]
#[derive(Debug)]
pub struct NdeltaBuf {
    pub data: *mut u8,
    pub len: usize,
}

impl NdeltaBuf {
    const fn empty() -> Self {
        Self {
            data: ptr::null_mut(),
            len: 0,
        }
    }

    fn from_vec(vec: Vec<u8>) -> Self {
        if vec.is_empty() {
            return Self::empty();
        }
        let boxed = vec.into_boxed_slice();
        let len = boxed.len();
        let data = Box::into_raw(boxed).cast::<u8>();
        Self { data, len }
    }
}

/// Delta inspection metadata matching `ndelta_info_t` in `include/ndelta.h`.
#[repr(C)]
#[derive(Debug)]
pub struct NdeltaInfo {
    pub has_output_len: bool,
    pub output_len: usize,
    pub versions_needed: usize,
    pub checked: bool,
    pub features: *const *const c_char,
    pub features_len: usize,
}

impl NdeltaInfo {
    const fn empty() -> Self {
        Self {
            has_output_len: false,
            output_len: 0,
            versions_needed: 0,
            checked: false,
            features: ptr::null(),
            features_len: 0,
        }
    }

    fn from_info(info: Info) -> Self {
        let mut ptrs: Vec<*const c_char> = Vec::with_capacity(info.features.len());
        for feat in info.features {
            if let Ok(cs) = CString::new(feat) {
                ptrs.push(cs.into_raw().cast_const());
            }
        }
        let (features, features_len) = if ptrs.is_empty() {
            (ptr::null(), 0)
        } else {
            let boxed = ptrs.into_boxed_slice();
            let len = boxed.len();
            let raw = Box::into_raw(boxed).cast::<*const c_char>();
            (raw.cast_const(), len)
        };
        Self {
            has_output_len: info.output_len.is_some(),
            output_len: info.output_len.unwrap_or(0),
            versions_needed: info.versions_needed,
            checked: info.checked,
            features,
            features_len,
        }
    }
}

/// History entry matching `ndelta_version_t` in `include/ndelta.h`.
///
/// Uses fixed-width `i32` for `kind` (matching `typedef int32_t ndelta_version_kind_t`)
/// so `-fshort-enums` cannot alter struct layout and invalid tags return
/// `NdeltaError::InvalidArgument`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NdeltaVersion {
    pub kind: i32,
    pub data: *const u8,
    pub len: usize,
}

/// Opaque encoder options wrapper keeping `Limits` in sync for named limit setters.
pub struct NdeltaOptions {
    opts: Options,
    limits: Limits,
}

/// Opaque decoder options wrapper.
pub struct NdeltaDecodeOptions {
    opts: DecodeOptions,
}

/// Opaque reusable encoder handle.
pub struct NdeltaEncoder {
    inner: Encoder,
}

/// Opaque reusable decoder handle.
pub struct NdeltaDecoder {
    inner: Decoder,
}

/// Opaque stateful history chain handle.
pub struct NdeltaChain {
    inner: Chain,
}

#[derive(Default)]
struct LastError {
    message: CString,
    missing_feature: Option<CString>,
    needs_earlier: usize,
}

thread_local! {
    static LAST_ERROR: RefCell<LastError> = RefCell::new(LastError::default());
}

fn clear_last_error() {
    let _ = LAST_ERROR.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            guard.message = CString::default();
            guard.missing_feature = None;
            guard.needs_earlier = 0;
        }
    });
}

fn set_last_error_text(msg: &str) {
    let clean = msg.replace('\0', " ");
    let cs = CString::new(clean).unwrap_or_default();
    let _ = LAST_ERROR.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            guard.message = cs;
            guard.missing_feature = None;
            guard.needs_earlier = 0;
        }
    });
}

fn set_ndelta_error(err: Error) -> NdeltaError {
    let code = match err {
        Error::Truncated => NdeltaError::Truncated,
        Error::Corrupt => NdeltaError::Corrupt,
        Error::TooLarge => NdeltaError::TooLarge,
        Error::UnsupportedVersion => NdeltaError::UnsupportedVersion,
        Error::MissingFeature(_) => NdeltaError::MissingFeature,
        Error::NeedsEarlier(_) => NdeltaError::NeedsEarlier,
        Error::Mismatch => NdeltaError::Mismatch,
        _ => NdeltaError::Other,
    };
    let text = err.to_string().replace('\0', " ");
    let cs = CString::new(text).unwrap_or_default();
    let missing_feature = match err {
        Error::MissingFeature(feat) => CString::new(feat).ok(),
        _ => None,
    };
    let needs_earlier = match err {
        Error::NeedsEarlier(n) => n,
        _ => 0,
    };
    let _ = LAST_ERROR.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            guard.message = cs;
            guard.missing_feature = missing_feature;
            guard.needs_earlier = needs_earlier;
        }
    });
    code
}

fn invalid_arg(msg: &str) -> NdeltaError {
    set_last_error_text(msg);
    NdeltaError::InvalidArgument
}

fn guard_err(f: impl FnOnce() -> NdeltaError) -> NdeltaError {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_) => {
            let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                set_last_error_text("internal Rust panic caught at FFI boundary");
            }));
            NdeltaError::Panic
        }
    }
}

fn guard_ptr<T>(f: impl FnOnce() -> *mut T) -> *mut T {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(p) => p,
        Err(_) => {
            let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                set_last_error_text("internal Rust panic caught at FFI boundary");
            }));
            ptr::null_mut()
        }
    }
}

unsafe fn bytes_from_raw<'a>(ptr: *const u8, len: usize, name: &str) -> Result<&'a [u8], NdeltaError> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(invalid_arg(&format!("{name} is NULL with non-zero length")));
    }
    if len > isize::MAX as usize {
        return Err(invalid_arg(&format!("{name} length exceeds isize::MAX")));
    }
    Ok(unsafe { slice::from_raw_parts(ptr, len) })
}

unsafe fn versions_from_raw<'a>(
    ptr: *const NdeltaVersion,
    len: usize,
) -> Result<Vec<Version<'a>>, NdeltaError> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if ptr.is_null() {
        return Err(invalid_arg("history is NULL with non-zero length"));
    }
    if len > (isize::MAX as usize) / std::mem::size_of::<NdeltaVersion>() {
        return Err(invalid_arg("history length exceeds addressable memory"));
    }
    let raw = unsafe { slice::from_raw_parts(ptr, len) };
    let mut out = Vec::with_capacity(len);
    for (idx, item) in raw.iter().enumerate() {
        let data = unsafe { bytes_from_raw(item.data, item.len, &format!("history[{idx}].data")) }?;
        let ver = match item.kind {
            0 => Version::Data(data),
            1 => Version::Delta(data),
            other => {
                return Err(invalid_arg(&format!(
                    "history[{idx}].kind has invalid value {other}"
                )));
            }
        };
        out.push(ver);
    }
    Ok(out)
}

unsafe fn read_options(opts: *const NdeltaOptions) -> Options {
    if opts.is_null() {
        Options::new()
    } else {
        unsafe { (*opts).opts }
    }
}

unsafe fn read_decode_options(opts: *const NdeltaDecodeOptions) -> DecodeOptions {
    if opts.is_null() {
        DecodeOptions::new()
    } else {
        unsafe { (*opts).opts }
    }
}

/// Returns true if byte ranges `a` and `b` overlap in address space.
///
/// Used by `ndelta_chain_push`, `ndelta_chain_read`, and `ndelta_chain_read_ref`
/// so callers can safely pass bytes borrowed from `ndelta_chain_latest` back into
/// the same chain without aliasing or use-after-free when `Chain::remember` evicts
/// the previous version.
fn slice_overlaps(a: &[u8], b: Option<&[u8]>) -> bool {
    let Some(b) = b else {
        return false;
    };
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let a_start = a.as_ptr() as usize;
    let a_end = a_start.saturating_add(a.len());
    let b_start = b.as_ptr() as usize;
    let b_end = b_start.saturating_add(b.len());
    a_start < b_end && b_start < a_end
}

/* ---- Version & error helpers ---- */

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_version() -> *const c_char {
    VERSION_CSTR.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_error_message(err: i32) -> *const c_char {
    let msg: &CStr = match err {
        0 => c"ok",
        1 => c"delta is truncated (or does not match the base)",
        2 => c"delta is corrupt or does not match the base",
        3 => c"delta exceeds the decode's output or memory limit",
        4 => c"delta has an unknown format version (or is not an ndelta delta)",
        5 => c"delta requires a feature excluded from this build",
        6 => c"delta requires more earlier history versions",
        7 => c"rebuilt data does not match the delta checksum",
        8 => c"invalid argument",
        9 => c"internal panic",
        10 => c"other ndelta error",
        _ => c"unknown error",
    };
    msg.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_last_error_message() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| {
            slot.try_borrow()
                .map(|g| g.message.as_ptr())
                .unwrap_or_else(|_| EMPTY_CSTR.as_ptr())
        })
        .unwrap_or_else(|_| EMPTY_CSTR.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_last_error_missing_feature() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| {
            slot.try_borrow()
                .ok()
                .and_then(|g| g.missing_feature.as_ref().map(|cs| cs.as_ptr()))
                .unwrap_or(ptr::null())
        })
        .unwrap_or(ptr::null())
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_last_error_needs_earlier() -> usize {
    LAST_ERROR
        .try_with(|slot| slot.try_borrow().map(|g| g.needs_earlier).unwrap_or(0))
        .unwrap_or(0)
}

/* ---- Memory management ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_buf_free(buf: *mut NdeltaBuf) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if buf.is_null() {
            return;
        }
        let b = unsafe { &mut *buf };
        if !b.data.is_null() && b.len > 0 {
            let slice_ptr = ptr::slice_from_raw_parts_mut(b.data, b.len);
            drop(unsafe { Box::from_raw(slice_ptr) });
        }
        b.data = ptr::null_mut();
        b.len = 0;
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_info_free(info: *mut NdeltaInfo) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        let i = unsafe { &mut *info };
        if !i.features.is_null() && i.features_len > 0 {
            let slice_ptr = ptr::slice_from_raw_parts_mut(i.features.cast_mut(), i.features_len);
            let boxed = unsafe { Box::from_raw(slice_ptr) };
            for &s in &*boxed {
                if !s.is_null() {
                    drop(unsafe { CString::from_raw(s.cast_mut()) });
                }
            }
        }
        *i = NdeltaInfo::empty();
    }));
}

/* ---- Encode options ---- */

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_options_new() -> *mut NdeltaOptions {
    guard_ptr(|| {
        Box::into_raw(Box::new(NdeltaOptions {
            opts: Options::new(),
            limits: Limits::new(),
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_options_level(level: u8) -> *mut NdeltaOptions {
    guard_ptr(|| {
        Box::into_raw(Box::new(NdeltaOptions {
            opts: Options::level(level),
            limits: Limits::new(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_clone(opts: *const NdeltaOptions) -> *mut NdeltaOptions {
    guard_ptr(|| {
        if opts.is_null() {
            return Box::into_raw(Box::new(NdeltaOptions {
                opts: Options::new(),
                limits: Limits::new(),
            }));
        }
        let src = unsafe { &*opts };
        Box::into_raw(Box::new(NdeltaOptions {
            opts: src.opts,
            limits: src.limits,
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_free(opts: *mut NdeltaOptions) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if !opts.is_null() {
            drop(unsafe { Box::from_raw(opts) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_history_window_count(opts: *const NdeltaOptions) -> usize {
    panic::catch_unwind(AssertUnwindSafe(|| {
        let o = unsafe { read_options(opts) };
        ndelta::history_window(o)
    }))
    .unwrap_or(0)
}

macro_rules! opt_bool_setter {
    ($fn_name:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $fn_name(opts: *mut NdeltaOptions, enable: bool) -> NdeltaError {
            guard_err(|| {
                let Some(o) = (unsafe { opts.as_mut() }) else {
                    return invalid_arg("opts is NULL");
                };
                o.opts = o.opts.$method(enable);
                clear_last_error();
                NdeltaError::Ok
            })
        }
    };
}

opt_bool_setter!(ndelta_options_set_check, check);
opt_bool_setter!(ndelta_options_set_big_streams, big_streams);
opt_bool_setter!(ndelta_options_set_containers, containers);
opt_bool_setter!(ndelta_options_set_corrections, corrections);
opt_bool_setter!(ndelta_options_set_xz, xz);
opt_bool_setter!(ndelta_options_set_zstd, zstd);
opt_bool_setter!(ndelta_options_set_xz_high, xz_high);
opt_bool_setter!(ndelta_options_set_zstd_high, zstd_high);
opt_bool_setter!(ndelta_options_set_jvm, jvm);
opt_bool_setter!(ndelta_options_set_fonts, fonts);
opt_bool_setter!(ndelta_options_set_base64, base64);
opt_bool_setter!(ndelta_options_set_words, words);
opt_bool_setter!(ndelta_options_set_cm, cm);
opt_bool_setter!(ndelta_options_set_codesign, codesign);
opt_bool_setter!(ndelta_options_set_call_sites, call_sites);
opt_bool_setter!(ndelta_options_set_zstd_after, zstd_after);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_set_threads(
    opts: *mut NdeltaOptions,
    threads: usize,
) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.threads(threads);
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_set_max_slowdown(
    opts: *mut NdeltaOptions,
    percent: u16,
) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.max_slowdown(Some(percent));
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_clear_max_slowdown(opts: *mut NdeltaOptions) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.max_slowdown(None);
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_set_search_depth(
    opts: *mut NdeltaOptions,
    depth: u8,
) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.search_depth(depth);
        clear_last_error();
        NdeltaError::Ok
    })
}

macro_rules! opt_usize_option_setters {
    ($set_fn:ident, $clear_fn:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $set_fn(opts: *mut NdeltaOptions, value: usize) -> NdeltaError {
            guard_err(|| {
                let Some(o) = (unsafe { opts.as_mut() }) else {
                    return invalid_arg("opts is NULL");
                };
                o.opts = o.opts.$method(Some(value));
                clear_last_error();
                NdeltaError::Ok
            })
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $clear_fn(opts: *mut NdeltaOptions) -> NdeltaError {
            guard_err(|| {
                let Some(o) = (unsafe { opts.as_mut() }) else {
                    return invalid_arg("opts is NULL");
                };
                o.opts = o.opts.$method(None);
                clear_last_error();
                NdeltaError::Ok
            })
        }
    };
}

opt_usize_option_setters!(
    ndelta_options_set_history_window,
    ndelta_options_clear_history_window,
    history_window
);
opt_usize_option_setters!(
    ndelta_options_set_history_bytes,
    ndelta_options_clear_history_bytes,
    history_bytes
);
opt_usize_option_setters!(
    ndelta_options_set_history_refs,
    ndelta_options_clear_history_refs,
    history_refs
);

unsafe fn apply_limit(
    opts: *mut NdeltaOptions,
    name: *const c_char,
    value: Option<u64>,
) -> NdeltaError {
    let Some(o) = (unsafe { opts.as_mut() }) else {
        return invalid_arg("opts is NULL");
    };
    if name.is_null() {
        return invalid_arg("limit name is NULL");
    }
    let Ok(name_str) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return invalid_arg("limit name is not valid UTF-8");
    };
    match o.limits.set(name_str, value) {
        Ok(updated) => {
            o.limits = updated;
            o.opts = o.opts.limits(updated);
            clear_last_error();
            NdeltaError::Ok
        }
        Err(e) => invalid_arg(&e.to_string()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_set_limit(
    opts: *mut NdeltaOptions,
    name: *const c_char,
    value: u64,
) -> NdeltaError {
    guard_err(|| unsafe { apply_limit(opts, name, Some(value)) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_options_clear_limit(
    opts: *mut NdeltaOptions,
    name: *const c_char,
) -> NdeltaError {
    guard_err(|| unsafe { apply_limit(opts, name, None) })
}

/* ---- Decode options ---- */

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_decode_options_new() -> *mut NdeltaDecodeOptions {
    guard_ptr(|| {
        Box::into_raw(Box::new(NdeltaDecodeOptions {
            opts: DecodeOptions::new(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode_options_clone(
    opts: *const NdeltaDecodeOptions,
) -> *mut NdeltaDecodeOptions {
    guard_ptr(|| {
        if opts.is_null() {
            return Box::into_raw(Box::new(NdeltaDecodeOptions {
                opts: DecodeOptions::new(),
            }));
        }
        let src = unsafe { &*opts };
        Box::into_raw(Box::new(NdeltaDecodeOptions { opts: src.opts }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode_options_free(opts: *mut NdeltaDecodeOptions) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if !opts.is_null() {
            drop(unsafe { Box::from_raw(opts) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode_options_set_max_output(
    opts: *mut NdeltaDecodeOptions,
    bytes: usize,
) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.max_output(bytes);
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode_options_set_threads(
    opts: *mut NdeltaDecodeOptions,
    threads: usize,
) -> NdeltaError {
    guard_err(|| {
        let Some(o) = (unsafe { opts.as_mut() }) else {
            return invalid_arg("opts is NULL");
        };
        o.opts = o.opts.threads(threads);
        clear_last_error();
        NdeltaError::Ok
    })
}

macro_rules! dec_opt_usize_option_setters {
    ($set_fn:ident, $clear_fn:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $set_fn(
            opts: *mut NdeltaDecodeOptions,
            bytes: usize,
        ) -> NdeltaError {
            guard_err(|| {
                let Some(o) = (unsafe { opts.as_mut() }) else {
                    return invalid_arg("opts is NULL");
                };
                o.opts = o.opts.$method(Some(bytes));
                clear_last_error();
                NdeltaError::Ok
            })
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $clear_fn(opts: *mut NdeltaDecodeOptions) -> NdeltaError {
            guard_err(|| {
                let Some(o) = (unsafe { opts.as_mut() }) else {
                    return invalid_arg("opts is NULL");
                };
                o.opts = o.opts.$method(None);
                clear_last_error();
                NdeltaError::Ok
            })
        }
    };
}

dec_opt_usize_option_setters!(
    ndelta_decode_options_set_max_memory,
    ndelta_decode_options_clear_max_memory,
    max_memory
);
dec_opt_usize_option_setters!(
    ndelta_decode_options_set_stream_ahead,
    ndelta_decode_options_clear_stream_ahead,
    stream_ahead
);
dec_opt_usize_option_setters!(
    ndelta_decode_options_set_xz_memory,
    ndelta_decode_options_clear_xz_memory,
    xz_memory
);

/* ---- One-shot encode / decode ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_encode(
    base: *const u8,
    base_len: usize,
    new_data: *const u8,
    new_len: usize,
    opts: *const NdeltaOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let base_slice = match unsafe { bytes_from_raw(base, base_len, "base") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let new_slice = match unsafe { bytes_from_raw(new_data, new_len, "new_data") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_options(opts) };
        let delta = ndelta::encode_with(base_slice, new_slice, options);
        unsafe { ptr::write(out, NdeltaBuf::from_vec(delta)) };
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode(
    base: *const u8,
    base_len: usize,
    delta: *const u8,
    delta_len: usize,
    opts: *const NdeltaDecodeOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let base_slice = match unsafe { bytes_from_raw(base, base_len, "base") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_decode_options(opts) };
        match ndelta::decode_with(base_slice, delta_slice, options) {
            Ok(rebuilt) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(rebuilt)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

/* ---- Inspection ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decoded_len(
    base_len: usize,
    delta: *const u8,
    delta_len: usize,
    out_len: *mut usize,
) -> NdeltaError {
    guard_err(|| {
        if out_len.is_null() {
            return invalid_arg("out_len is NULL");
        }
        unsafe { ptr::write(out_len, 0) };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        match ndelta::decoded_len(base_len, delta_slice) {
            Ok(n) => {
                unsafe { ptr::write(out_len, n) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_inspect(
    base_len: usize,
    delta: *const u8,
    delta_len: usize,
    out_info: *mut NdeltaInfo,
) -> NdeltaError {
    guard_err(|| {
        if out_info.is_null() {
            return invalid_arg("out_info is NULL");
        }
        unsafe { ptr::write(out_info, NdeltaInfo::empty()) };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        match ndelta::inspect(base_len, delta_slice) {
            Ok(info) => {
                let raw = NdeltaInfo::from_info(info);
                unsafe { ptr::write(out_info, raw) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_inspect_delta(
    delta: *const u8,
    delta_len: usize,
    out_info: *mut NdeltaInfo,
) -> NdeltaError {
    guard_err(|| {
        if out_info.is_null() {
            return invalid_arg("out_info is NULL");
        }
        unsafe { ptr::write(out_info, NdeltaInfo::empty()) };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        match ndelta::inspect_delta(delta_slice) {
            Ok(info) => {
                let raw = NdeltaInfo::from_info(info);
                unsafe { ptr::write(out_info, raw) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

/* ---- Reusable encoder / decoder ---- */

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_encoder_new() -> *mut NdeltaEncoder {
    guard_ptr(|| {
        Box::into_raw(Box::new(NdeltaEncoder {
            inner: Encoder::new(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_encoder_free(enc: *mut NdeltaEncoder) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if !enc.is_null() {
            drop(unsafe { Box::from_raw(enc) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_encoder_encode(
    enc: *mut NdeltaEncoder,
    base: *const u8,
    base_len: usize,
    new_data: *const u8,
    new_len: usize,
    opts: *const NdeltaOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let Some(enc_ref) = (unsafe { enc.as_mut() }) else {
            return invalid_arg("enc is NULL");
        };
        let base_slice = match unsafe { bytes_from_raw(base, base_len, "base") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let new_slice = match unsafe { bytes_from_raw(new_data, new_len, "new_data") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_options(opts) };
        let mut buf = Vec::new();
        match enc_ref.inner.encode_into(base_slice, new_slice, options, &mut buf) {
            Ok(()) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(buf)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_encoder_encode_history(
    enc: *mut NdeltaEncoder,
    history: *const NdeltaVersion,
    history_len: usize,
    new_data: *const u8,
    new_len: usize,
    opts: *const NdeltaOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let Some(enc_ref) = (unsafe { enc.as_mut() }) else {
            return invalid_arg("enc is NULL");
        };
        let hist = match unsafe { versions_from_raw(history, history_len) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        let new_slice = match unsafe { bytes_from_raw(new_data, new_len, "new_data") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_options(opts) };
        let mut buf = Vec::new();
        match enc_ref.inner.encode_into(&hist[..], new_slice, options, &mut buf) {
            Ok(()) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(buf)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ndelta_decoder_new() -> *mut NdeltaDecoder {
    guard_ptr(|| {
        Box::into_raw(Box::new(NdeltaDecoder {
            inner: Decoder::new(),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decoder_free(dec: *mut NdeltaDecoder) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if !dec.is_null() {
            drop(unsafe { Box::from_raw(dec) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decoder_decode(
    dec: *mut NdeltaDecoder,
    base: *const u8,
    base_len: usize,
    delta: *const u8,
    delta_len: usize,
    opts: *const NdeltaDecodeOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let Some(dec_ref) = (unsafe { dec.as_mut() }) else {
            return invalid_arg("dec is NULL");
        };
        let base_slice = match unsafe { bytes_from_raw(base, base_len, "base") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_decode_options(opts) };
        let mut buf = Vec::new();
        match dec_ref.inner.decode_into(base_slice, delta_slice, options, &mut buf) {
            Ok(()) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(buf)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decoder_decode_history(
    dec: *mut NdeltaDecoder,
    history: *const NdeltaVersion,
    history_len: usize,
    delta: *const u8,
    delta_len: usize,
    opts: *const NdeltaDecodeOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let Some(dec_ref) = (unsafe { dec.as_mut() }) else {
            return invalid_arg("dec is NULL");
        };
        let hist = match unsafe { versions_from_raw(history, history_len) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_decode_options(opts) };
        let mut buf = Vec::new();
        match dec_ref.inner.decode_into(&hist[..], delta_slice, options, &mut buf) {
            Ok(()) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(buf)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

/* ---- Multi-version histories & Chain ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_encode_history(
    history: *const NdeltaVersion,
    history_len: usize,
    new_data: *const u8,
    new_len: usize,
    opts: *const NdeltaOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let hist = match unsafe { versions_from_raw(history, history_len) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        let new_slice = match unsafe { bytes_from_raw(new_data, new_len, "new_data") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_options(opts) };
        match ndelta::encode_with(&hist[..], new_slice, options) {
            Ok(delta) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(delta)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_decode_history(
    history: *const NdeltaVersion,
    history_len: usize,
    delta: *const u8,
    delta_len: usize,
    opts: *const NdeltaDecodeOptions,
    out: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out.is_null() {
            return invalid_arg("out is NULL");
        }
        unsafe { ptr::write(out, NdeltaBuf::empty()) };
        let hist = match unsafe { versions_from_raw(history, history_len) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let options = unsafe { read_decode_options(opts) };
        match ndelta::decode_with(&hist[..], delta_slice, options) {
            Ok(rebuilt) => {
                unsafe { ptr::write(out, NdeltaBuf::from_vec(rebuilt)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_new(opts: *const NdeltaOptions) -> *mut NdeltaChain {
    guard_ptr(|| {
        let options = unsafe { read_options(opts) };
        Box::into_raw(Box::new(NdeltaChain {
            inner: Chain::new(options),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_after(
    history: *const NdeltaVersion,
    history_len: usize,
    opts: *const NdeltaOptions,
    decode_opts: *const NdeltaDecodeOptions,
    out_chain: *mut *mut NdeltaChain,
) -> NdeltaError {
    guard_err(|| {
        if out_chain.is_null() {
            return invalid_arg("out_chain is NULL");
        }
        unsafe { ptr::write(out_chain, ptr::null_mut()) };
        let hist = match unsafe { versions_from_raw(history, history_len) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        let options = unsafe { read_options(opts) };
        let dec_options = unsafe { read_decode_options(decode_opts) };
        match Chain::after(&hist, options, dec_options) {
            Ok(chain) => {
                let raw = Box::into_raw(Box::new(NdeltaChain { inner: chain }));
                unsafe { ptr::write(out_chain, raw) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_free(chain: *mut NdeltaChain) {
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        if !chain.is_null() {
            drop(unsafe { Box::from_raw(chain) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_push(
    chain: *mut NdeltaChain,
    new_data: *const u8,
    new_len: usize,
    out_delta: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out_delta.is_null() {
            return invalid_arg("out_delta is NULL");
        }
        unsafe { ptr::write(out_delta, NdeltaBuf::empty()) };
        let Some(chain_ref) = (unsafe { chain.as_mut() }) else {
            return invalid_arg("chain is NULL");
        };
        let new_slice = match unsafe { bytes_from_raw(new_data, new_len, "new_data") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        // Avoid aliasing/UAF if caller passed bytes borrowed from `ndelta_chain_latest`.
        let owned;
        let input = if slice_overlaps(new_slice, chain_ref.inner.latest()) {
            owned = new_slice.to_vec();
            &owned[..]
        } else {
            new_slice
        };
        let delta = chain_ref.inner.push(input);
        unsafe { ptr::write(out_delta, NdeltaBuf::from_vec(delta)) };
        clear_last_error();
        NdeltaError::Ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_read(
    chain: *mut NdeltaChain,
    delta: *const u8,
    delta_len: usize,
    decode_opts: *const NdeltaDecodeOptions,
    out_data: *mut NdeltaBuf,
) -> NdeltaError {
    guard_err(|| {
        if out_data.is_null() {
            return invalid_arg("out_data is NULL");
        }
        unsafe { ptr::write(out_data, NdeltaBuf::empty()) };
        let Some(chain_ref) = (unsafe { chain.as_mut() }) else {
            return invalid_arg("chain is NULL");
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let owned;
        let input = if slice_overlaps(delta_slice, chain_ref.inner.latest()) {
            owned = delta_slice.to_vec();
            &owned[..]
        } else {
            delta_slice
        };
        let dec_options = unsafe { read_decode_options(decode_opts) };
        match chain_ref.inner.read(input, dec_options) {
            Ok(rebuilt) => {
                unsafe { ptr::write(out_data, NdeltaBuf::from_vec(rebuilt)) };
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_read_ref(
    chain: *mut NdeltaChain,
    delta: *const u8,
    delta_len: usize,
    decode_opts: *const NdeltaDecodeOptions,
    out_data: *mut *const u8,
    out_len: *mut usize,
) -> NdeltaError {
    guard_err(|| {
        if !out_data.is_null() {
            unsafe { ptr::write(out_data, ptr::null()) };
        }
        if !out_len.is_null() {
            unsafe { ptr::write(out_len, 0) };
        }
        let Some(chain_ref) = (unsafe { chain.as_mut() }) else {
            return invalid_arg("chain is NULL");
        };
        let delta_slice = match unsafe { bytes_from_raw(delta, delta_len, "delta") } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let owned;
        let input = if slice_overlaps(delta_slice, chain_ref.inner.latest()) {
            owned = delta_slice.to_vec();
            &owned[..]
        } else {
            delta_slice
        };
        let dec_options = unsafe { read_decode_options(decode_opts) };
        match chain_ref.inner.read_ref(input, dec_options) {
            Ok(bytes) => {
                if !out_data.is_null() {
                    let p = if bytes.is_empty() {
                        ptr::null()
                    } else {
                        bytes.as_ptr()
                    };
                    unsafe { ptr::write(out_data, p) };
                }
                if !out_len.is_null() {
                    unsafe { ptr::write(out_len, bytes.len()) };
                }
                clear_last_error();
                NdeltaError::Ok
            }
            Err(e) => set_ndelta_error(e),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_len(chain: *const NdeltaChain) -> usize {
    panic::catch_unwind(AssertUnwindSafe(|| {
        let Some(c) = (unsafe { chain.as_ref() }) else {
            return 0;
        };
        c.inner.len()
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ndelta_chain_latest(
    chain: *const NdeltaChain,
    out_data: *mut *const u8,
    out_len: *mut usize,
) -> bool {
    panic::catch_unwind(AssertUnwindSafe(|| {
        if !out_data.is_null() {
            unsafe { ptr::write(out_data, ptr::null()) };
        }
        if !out_len.is_null() {
            unsafe { ptr::write(out_len, 0) };
        }
        let Some(c) = (unsafe { chain.as_ref() }) else {
            return false;
        };
        match c.inner.latest() {
            Some(bytes) => {
                if !out_data.is_null() {
                    let p = if bytes.is_empty() {
                        ptr::null()
                    } else {
                        bytes.as_ptr()
                    };
                    unsafe { ptr::write(out_data, p) };
                }
                if !out_len.is_null() {
                    unsafe { ptr::write(out_len, bytes.len()) };
                }
                true
            }
            None => false,
        }
    }))
    .unwrap_or(false)
}
