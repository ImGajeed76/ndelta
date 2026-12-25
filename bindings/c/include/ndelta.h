/*
 * ndelta C11 API (version 0.1.0)
 *
 * Pure-Rust delta compression exposed over a C11 ABI (0.1 series).
 *
 * Conventions and safety contract:
 *   - Status codes: functions returning `ndelta_error_t` return `NDELTA_OK` (0)
 *     on success and a non-zero error code on failure. New error codes may be
 *     added in future minor versions.
 *   - Error details: on failure, thread-local detail is available via
 *     `ndelta_last_error_message()`, `ndelta_last_error_missing_feature()`, and
 *     `ndelta_last_error_needs_earlier()`. Successful status-returning calls
 *     clear the thread-local error; constructors, clones, frees, and read-only
 *     queries do not clear it on success. Returned error strings remain valid
 *     only until the next `ndelta_*` call on the same thread or thread exit;
 *     copy them if you need them to outlive the next call.
 *   - Input slices: `(NULL, 0)` is accepted as an empty slice. A `NULL` pointer
 *     with non-zero length returns `NDELTA_ERR_INVALID_ARGUMENT`. Non-empty
 *     input pointers must be properly aligned, point to initialized readable
 *     memory within a single allocation, and remain immutable for the duration
 *     of the call.
 *   - Output parameters: caller-provided output slots (`ndelta_buf_t *`,
 *     `ndelta_info_t *`, `size_t *`, `ndelta_chain_t **`, etc.) may be
 *     uninitialized on entry; they must be properly aligned, writable, and
 *     disjoint from all inputs, handles, and other output pointers. Output
 *     slots are overwritten without freeing any previous value, so free a live
 *     `ndelta_buf_t` or `ndelta_info_t` before reusing its slot.
 *   - Ownership: `ndelta_buf_t` and `ndelta_info_t` values returned by the
 *     library MUST be released with `ndelta_buf_free()` / `ndelta_info_free()`.
 *     Never pass their internal pointers to `free()`, do not modify `len` or
 *     `features_len`, and do not free two shallow copies of the same struct.
 *     Calling `ndelta_buf_free()` / `ndelta_info_free()` repeatedly on the same
 *     already-freed (zeroed) struct or on `NULL` is safe. Opaque handles
 *     (`ndelta_*_t *`) must be freed at most once (NULL is a no-op).
 *   - Untrusted deltas: passing `NULL` for `const ndelta_decode_options_t *`
 *     selects library defaults with NO output size limit and NO memory limit.
 *     When decoding untrusted deltas, always pass a `ndelta_decode_options_t`
 *     with both `max_output` and `max_memory` set.
 *   - Thread safety: opaque handles (`ndelta_encoder_t`, `ndelta_decoder_t`,
 *     `ndelta_chain_t`, `ndelta_options_t`, `ndelta_decode_options_t`) are NOT
 *     safe for concurrent mutation. Synchronize any mutation or free against
 *     every other access to the same handle, or keep one handle per thread.
 *   - Thread stack size: release builds require at least 256 KiB of thread
 *     stack space (debug builds require ~512 KiB; recommend >= 1 MiB for
 *     margin). On platforms with small default thread stacks (such as musl's
 *     128 KiB pthread stack), increase the thread stack size before calling
 *     `ndelta_*`.
 *   - Panics and OOM: functions catch Rust unwinds internally and return
 *     `NDELTA_ERR_PANIC` (or `NULL` for constructors) rather than unwinding
 *     across C. Caught panics may still print diagnostics to stderr, and any
 *     mutable handle involved in a `NDELTA_ERR_PANIC` should be discarded.
 *     During thread-local destruction (e.g. C++ `thread_local` destructors),
 *     encode/decode may return `NDELTA_ERR_PANIC` if internal TLS caches are
 *     already torn down, while handle frees and error getters remain safe.
 *     Out-of-memory conditions and violations of C pointer preconditions cannot
 *     be caught and may abort the process.
 */

#ifndef NDELTA_H
#define NDELTA_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define NDELTA_VERSION_MAJOR 0
#define NDELTA_VERSION_MINOR 1
#define NDELTA_VERSION_PATCH 0
#define NDELTA_MAX_LEVEL     6

/* ---- Error codes (fixed 32-bit ABI regardless of -fshort-enums) ---- */

typedef int32_t ndelta_error_t;

enum {
    NDELTA_OK                      = 0,
    NDELTA_ERR_TRUNCATED           = 1,
    NDELTA_ERR_CORRUPT             = 2,
    NDELTA_ERR_TOO_LARGE           = 3,
    NDELTA_ERR_UNSUPPORTED_VERSION = 4,
    NDELTA_ERR_MISSING_FEATURE     = 5,
    NDELTA_ERR_NEEDS_EARLIER       = 6,
    NDELTA_ERR_MISMATCH            = 7,
    NDELTA_ERR_INVALID_ARGUMENT    = 8,
    NDELTA_ERR_PANIC               = 9,
    NDELTA_ERR_OTHER               = 10
};

/* ---- Opaque handle types ---- */

typedef struct ndelta_options        ndelta_options_t;
typedef struct ndelta_decode_options ndelta_decode_options_t;
typedef struct ndelta_encoder        ndelta_encoder_t;
typedef struct ndelta_decoder        ndelta_decoder_t;
typedef struct ndelta_chain          ndelta_chain_t;

/* ---- Owned byte buffer ---- */

typedef struct ndelta_buf {
    uint8_t *data;
    size_t   len;
} ndelta_buf_t;

/* ---- Delta inspection metadata ---- */

typedef struct ndelta_info {
    bool               has_output_len;
    size_t             output_len;
    size_t             versions_needed;
    bool               checked;
    const char *const *features;
    size_t             features_len;
} ndelta_info_t;

/* ---- History version entry (fixed 32-bit kind ABI) ---- */

typedef int32_t ndelta_version_kind_t;

enum {
    NDELTA_VERSION_DATA  = 0,
    NDELTA_VERSION_DELTA = 1
};

typedef struct ndelta_version_s {
    ndelta_version_kind_t kind;
    const uint8_t        *data;
    size_t                len;
} ndelta_version_t;

/* ---- Version & error helpers ---- */

/* Static NUL-terminated library version string (e.g. "0.1.0"). */
const char *ndelta_version(void);

/* Static NUL-terminated summary for an error code. */
const char *ndelta_error_message(ndelta_error_t err);

/*
 * Thread-local detailed message for the calling thread (never NULL; "" when
 * cleared). Valid until the next `ndelta_*` call on this thread or thread exit.
 */
const char *ndelta_last_error_message(void);

/*
 * Thread-local missing feature name when the last error was
 * `NDELTA_ERR_MISSING_FEATURE`, else NULL. Valid until the next `ndelta_*`
 * call on this thread or thread exit.
 */
const char *ndelta_last_error_missing_feature(void);

/*
 * Thread-local required history version count when the last error was
 * `NDELTA_ERR_NEEDS_EARLIER`, else 0.
 */
size_t ndelta_last_error_needs_earlier(void);

/* ---- Memory management ---- */

/*
 * Frees a buffer returned by `ndelta_*` and zeroes `*buf`. Safe on NULL or
 * already-zeroed buffers. Do not pass an uninitialized struct.
 */
void ndelta_buf_free(ndelta_buf_t *buf);

/*
 * Frees feature metadata inside `*info` and zeroes `*info`. Safe on NULL or
 * already-zeroed structs. Do not pass an uninitialized struct.
 */
void ndelta_info_free(ndelta_info_t *info);

/* ---- Encode options ---- */

/* Allocates default encode options (level 3). Returns NULL only on panic. */
ndelta_options_t *ndelta_options_new(void);

/* Allocates encode options for `level` (0..=6; values > 6 clamp to 6). */
ndelta_options_t *ndelta_options_level(uint8_t level);

/* Clones `opts` (or allocates default options if `opts` is NULL). */
ndelta_options_t *ndelta_options_clone(const ndelta_options_t *opts);

void ndelta_options_free(ndelta_options_t *opts);

/*
 * Returns the total number of history versions kept/considered for `opts`
 * (including the immediately preceding version; SIZE_MAX if unlimited).
 * Passing NULL uses default options.
 */
size_t ndelta_options_history_window_count(const ndelta_options_t *opts);

ndelta_error_t ndelta_options_set_check(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_threads(ndelta_options_t *opts, size_t threads);

/* Sets the decode-time slowdown cap in percent (clamped to >= 100). */
ndelta_error_t ndelta_options_set_max_slowdown(ndelta_options_t *opts, uint16_t percent);

/* Removes the slowdown cap (unlimited; does NOT restore the level's default cap). */
ndelta_error_t ndelta_options_clear_max_slowdown(ndelta_options_t *opts);

/* Parser search depth multiplier (1..=16, clamped; default 1). */
ndelta_error_t ndelta_options_set_search_depth(ndelta_options_t *opts, uint8_t depth);
ndelta_error_t ndelta_options_set_big_streams(ndelta_options_t *opts, bool enable);

/*
 * History limits. Note that `history_window`, `history_bytes`, and `history_refs`
 * count earlier versions BESIDES the immediately preceding version (0 means
 * consider only the version right before).
 *
 * The `clear_*` functions remove the corresponding cap (setting it to unlimited;
 * they do NOT restore finite defaults such as 1 GiB for `history_bytes` or 7 for
 * `history_refs`).
 */
ndelta_error_t ndelta_options_set_history_window(ndelta_options_t *opts, size_t versions);
ndelta_error_t ndelta_options_clear_history_window(ndelta_options_t *opts);
ndelta_error_t ndelta_options_set_history_bytes(ndelta_options_t *opts, size_t bytes);
ndelta_error_t ndelta_options_clear_history_bytes(ndelta_options_t *opts);
ndelta_error_t ndelta_options_set_history_refs(ndelta_options_t *opts, size_t refs);
ndelta_error_t ndelta_options_clear_history_refs(ndelta_options_t *opts);

/* Layer switches (14 total; see ndelta reference docs for level defaults). */
ndelta_error_t ndelta_options_set_containers(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_corrections(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_xz(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_zstd(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_xz_high(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_zstd_high(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_jvm(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_fonts(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_base64(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_words(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_cm(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_codesign(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_call_sites(ndelta_options_t *opts, bool enable);
ndelta_error_t ndelta_options_set_zstd_after(ndelta_options_t *opts, bool enable);

/*
 * Named encoder limits (15 total). Values are in bytes for sizes or raw counts
 * for numeric limits, and out-of-range values return `NDELTA_ERR_INVALID_ARGUMENT`.
 * `ndelta_options_clear_limit()` removes an optional limit (sets it to unlimited)
 * and returns `NDELTA_ERR_INVALID_ARGUMENT` for non-optional limits.
 *
 * Limit names (default, range, clearable?):
 *   "suffix-array-max"     (256 MiB, 1 MiB..=1 GiB, no)
 *   "suffix-array-budget"  (96 MiB,  0..=u64::MAX,  yes)
 *   "index-bits"           (26,      16..=30 [26 on 32-bit], no)
 *   "stream-window"        (2 GiB,   1 MiB..=u64::MAX, yes)
 *   "stream-segment-log"   (23,      16..=30 [25 on 32-bit], no)
 *   "archive-stream-from"  (1 GiB,   0..=u64::MAX,  yes)
 *   "one-stream-max"       (32 MiB,  0..=u64::MAX,  yes)
 *   "self-stream-max"      (8 MiB,   0..=u64::MAX,  yes)
 *   "random-parse-max"     (8 MiB,   0..=u64::MAX,  yes)
 *   "archive-max-plain"    (2 GiB,   0..=4 GiB,     no)
 *   "corrections-full-max" (8 MiB,   0..=u64::MAX,  yes)
 *   "deflate-analysis-max" (256 MiB, 0..=u64::MAX,  yes)
 *   "xz-memory"            (1 GiB,   0..=u64::MAX,  yes)
 *   "zstd-after-max"       (8 MiB,   0..=u64::MAX,  yes)
 *   "base64-share"         (32,      1..=u64::MAX,  yes)
 */
ndelta_error_t ndelta_options_set_limit(ndelta_options_t *opts, const char *name, uint64_t value);
ndelta_error_t ndelta_options_clear_limit(ndelta_options_t *opts, const char *name);

/* ---- Decode options ---- */

/*
 * Allocates default decode options (unbounded output and memory; auto threads;
 * 64 MiB stream_ahead; 1 GiB xz_memory). For untrusted deltas, always set both
 * `max_output` and `max_memory`.
 */
ndelta_decode_options_t *ndelta_decode_options_new(void);

/* Clones `opts` (or allocates default decode options if `opts` is NULL). */
ndelta_decode_options_t *ndelta_decode_options_clone(const ndelta_decode_options_t *opts);

void ndelta_decode_options_free(ndelta_decode_options_t *opts);

ndelta_error_t ndelta_decode_options_set_max_output(ndelta_decode_options_t *opts, size_t bytes);
ndelta_error_t ndelta_decode_options_set_max_memory(ndelta_decode_options_t *opts, size_t bytes);

/* Removes the memory limit (unlimited, matching default). */
ndelta_error_t ndelta_decode_options_clear_max_memory(ndelta_decode_options_t *opts);

ndelta_error_t ndelta_decode_options_set_threads(ndelta_decode_options_t *opts, size_t threads);
ndelta_error_t ndelta_decode_options_set_stream_ahead(ndelta_decode_options_t *opts, size_t bytes);

/* Sets stream_ahead to `None` (one extra segment per thread, rather than the 64 MiB default). */
ndelta_error_t ndelta_decode_options_clear_stream_ahead(ndelta_decode_options_t *opts);

ndelta_error_t ndelta_decode_options_set_xz_memory(ndelta_decode_options_t *opts, size_t bytes);

/* Removes the xz decode memory cap (unlimited; does NOT restore the 1 GiB default). */
ndelta_error_t ndelta_decode_options_clear_xz_memory(ndelta_decode_options_t *opts);

/* ---- One-shot encode / decode ---- */

ndelta_error_t ndelta_encode(
    const uint8_t          *base,
    size_t                  base_len,
    const uint8_t          *new_data,
    size_t                  new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t           *out
);

ndelta_error_t ndelta_decode(
    const uint8_t                 *base,
    size_t                         base_len,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t                  *out
);

/* ---- Inspection ---- */

/*
 * Computes the rebuilt byte length from `base_len` and `delta` headers without
 * decoding. Fails with `NDELTA_ERR_NEEDS_EARLIER` for multi-version deltas.
 */
ndelta_error_t ndelta_decoded_len(
    size_t         base_len,
    const uint8_t *delta,
    size_t         delta_len,
    size_t        *out_len
);

/*
 * Inspects `delta` given `base_len`. `out_info->has_output_len` is false when
 * the delta's rebuilt size cannot be determined from `base_len` alone (for
 * example, multi-version history deltas or certain container/layer wrappers).
 * Free `*out_info` with `ndelta_info_free()`.
 */
ndelta_error_t ndelta_inspect(
    size_t         base_len,
    const uint8_t *delta,
    size_t         delta_len,
    ndelta_info_t *out_info
);

/*
 * Inspects `delta` without knowing `base_len`. `out_info->has_output_len` is
 * true only when the header encodes an exact length independent of base length.
 *
 * Caveat: ndelta deltas have no magic number, so `NDELTA_OK` here does NOT
 * prove that arbitrary input is a valid ndelta delta (random bytes may parse
 * as a trivial header). Free `*out_info` with `ndelta_info_free()`.
 */
ndelta_error_t ndelta_inspect_delta(
    const uint8_t *delta,
    size_t         delta_len,
    ndelta_info_t *out_info
);

/* ---- Reusable encoder / decoder ---- */

ndelta_encoder_t *ndelta_encoder_new(void);
void              ndelta_encoder_free(ndelta_encoder_t *enc);

ndelta_error_t ndelta_encoder_encode(
    ndelta_encoder_t       *enc,
    const uint8_t          *base,
    size_t                  base_len,
    const uint8_t          *new_data,
    size_t                  new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t           *out
);

/* `history` is ordered oldest-first; each entry is either full data or a delta. */
ndelta_error_t ndelta_encoder_encode_history(
    ndelta_encoder_t       *enc,
    const ndelta_version_t *history,
    size_t                  history_len,
    const uint8_t          *new_data,
    size_t                  new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t           *out
);

ndelta_decoder_t *ndelta_decoder_new(void);
void              ndelta_decoder_free(ndelta_decoder_t *dec);

ndelta_error_t ndelta_decoder_decode(
    ndelta_decoder_t              *dec,
    const uint8_t                 *base,
    size_t                         base_len,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t                  *out
);

/* `history` is ordered oldest-first; each entry is either full data or a delta. */
ndelta_error_t ndelta_decoder_decode_history(
    ndelta_decoder_t              *dec,
    const ndelta_version_t        *history,
    size_t                         history_len,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t                  *out
);

/* ---- Multi-version histories & Chain ---- */

/* `history` is ordered oldest-first. */
ndelta_error_t ndelta_encode_history(
    const ndelta_version_t *history,
    size_t                  history_len,
    const uint8_t          *new_data,
    size_t                  new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t           *out
);

/* `history` is ordered oldest-first. */
ndelta_error_t ndelta_decode_history(
    const ndelta_version_t        *history,
    size_t                         history_len,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t                  *out
);

ndelta_chain_t *ndelta_chain_new(const ndelta_options_t *opts);

/*
 * Seeds a new `ndelta_chain_t` from an oldest-first `history`. `decode_opts`
 * bounds any delta entries rebuilt while seeding (NULL means unbounded).
 */
ndelta_error_t ndelta_chain_after(
    const ndelta_version_t        *history,
    size_t                         history_len,
    const ndelta_options_t        *opts,
    const ndelta_decode_options_t *decode_opts,
    ndelta_chain_t               **out_chain
);

void ndelta_chain_free(ndelta_chain_t *chain);

/*
 * Encodes `new_data` against the chain's kept versions and records it as the
 * new latest version. Passing bytes borrowed from `ndelta_chain_latest()` (or
 * a subslice thereof) is safe: the implementation copies overlapping input
 * before mutating the chain.
 */
ndelta_error_t ndelta_chain_push(
    ndelta_chain_t *chain,
    const uint8_t  *new_data,
    size_t          new_len,
    ndelta_buf_t   *out_delta
);

/*
 * Decodes `delta` against the chain's kept versions, records the rebuilt
 * version as the new latest, and returns an owned copy in `*out_data`.
 * Passing bytes borrowed from `ndelta_chain_latest()` is safe (overlapping
 * input is copied before mutating the chain).
 */
ndelta_error_t ndelta_chain_read(
    ndelta_chain_t                *chain,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *decode_opts,
    ndelta_buf_t                  *out_data
);

/*
 * Zero-copy variant of `ndelta_chain_read()`: decodes `delta`, records it as
 * the chain's latest version, and writes a borrowed view of that stored version
 * to `*out_data` / `*out_len` (either output pointer may be NULL if unneeded).
 * Passing bytes borrowed from `ndelta_chain_latest()` is safe. If the rebuilt
 * version is empty, `*out_data` is set to NULL and `*out_len` to 0. The
 * borrowed pointer stays valid until the next mutating call on `chain` or
 * `ndelta_chain_free()`.
 */
ndelta_error_t ndelta_chain_read_ref(
    ndelta_chain_t                *chain,
    const uint8_t                 *delta,
    size_t                         delta_len,
    const ndelta_decode_options_t *decode_opts,
    const uint8_t                **out_data,
    size_t                        *out_len
);

size_t ndelta_chain_len(const ndelta_chain_t *chain);

/*
 * Borrows the latest version stored in `chain`. Returns true if the chain is
 * non-empty (writing pointer/length to `out_data`/`out_len`; if the latest
 * version is 0 bytes, returns true with `*out_data = NULL` and `*out_len = 0`),
 * or false if the chain has no versions yet (setting them to NULL/0).
 * The returned pointer is valid until the next mutating call on `chain` or
 * `ndelta_chain_free()`.
 */
bool ndelta_chain_latest(
    const ndelta_chain_t *chain,
    const uint8_t       **out_data,
    size_t               *out_len
);

#ifdef __cplusplus
}
#endif

#endif /* NDELTA_H */
