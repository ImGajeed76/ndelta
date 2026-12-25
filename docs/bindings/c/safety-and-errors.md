---
title: Memory, errors, and safety
description: Ownership rules, pointer preconditions, untrusted decode caps, thread stack requirements, status codes, and thread-local error details for libndelta.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/bindings/c/safety-and-errors
  type: reference
  applies_to:
    - ndelta >= 0.1
    - c >= 11
    - cpp >= 17
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - ndelta c errors
    - ndelta ffi safety
    - ndelta memory ownership
  prev: ./cpp-wrapper.md
---

# Memory, errors, and safety

## Ownership and pointer rules

- **Free with matching functions:** release `ndelta_buf_t` with `ndelta_buf_free(&buf)` and `ndelta_info_t` with `ndelta_info_free(&info)`. Never pass their internal pointers to C `free()`, do not modify `len` or `features_len`, and do not free two shallow copies of the same struct.
- **Repeated frees:** calling `ndelta_buf_free()` or `ndelta_info_free()` on `NULL` or on an already-freed (zeroed) struct is a safe no-op. Do not pass an uninitialized struct to `ndelta_*_free()`.
- **Output slots:** caller-provided output pointers (`ndelta_buf_t *`, `ndelta_info_t *`, `size_t *`, `ndelta_chain_t **`) may be uninitialized on entry, must be properly aligned and writable, and must be disjoint from all inputs, handles, and other outputs. Outputs are overwritten without freeing any previous value, so free a live `ndelta_buf_t` or `ndelta_info_t` before reusing the same slot.
- **Opaque handles:** every `ndelta_*_new()` / `ndelta_*_clone()` / `ndelta_chain_after()` handle must be freed at most once with its matching `ndelta_*_free()` (`NULL` is a no-op).
- **Input slices:** `(NULL, 0)` is accepted as an empty slice. Non-empty inputs must be properly aligned, point to initialized readable memory within one allocation, and stay immutable for the duration of the call.

## Thread safety and stack size

- **No concurrent mutation:** opaque handles (`ndelta_encoder_t`, `ndelta_decoder_t`, `ndelta_chain_t`, `ndelta_options_t`, `ndelta_decode_options_t`) are not safe for concurrent mutation. Synchronize any mutation or free against all other accesses to the same handle, or keep one handle per thread.
- **Stack size:** release builds require at least **256 KiB** of thread stack across all levels, and debug builds require roughly **512 KiB** (recommend **1 MiB or more** for margin). On platforms with small default pthread stacks such as musl (128 KiB), raise the thread stack size via `pthread_attr_setstacksize()` before calling `ndelta_*`.

## Untrusted deltas

Passing `NULL` for `const ndelta_decode_options_t *` disables output and memory caps. A small crafted delta can expand to gigabytes of output or intermediate layer buffers.

When decoding untrusted deltas, always pass a `ndelta_decode_options_t` (or `ndelta::DecodeOptions`) with both `max_output` and `max_memory` set. See [Decode untrusted deltas](../../how-to/untrusted-deltas.md) for the exact peak-heap accounting formula.

## Panics, OOM, and TLS teardown

- Fallible `extern "C"` functions catch Rust unwinds internally rather than unwinding across C: status-returning calls return `NDELTA_ERR_PANIC`, constructors and clones return `NULL`, and guarded queries fall back to `0` or `false`. Simple static or TLS getters (`ndelta_version()`, `ndelta_error_message()`, `ndelta_last_error_*()`) are panic-free without unwind guards. Caught panics may still print diagnostics to `stderr`, and any mutable handle involved in a `NDELTA_ERR_PANIC` should be discarded.
- Out-of-memory conditions and violations of C pointer preconditions cannot be caught and may abort the process.
- During thread-local destruction (such as C++ `thread_local` destructors), `encode`/`decode` calls may return `NDELTA_ERR_PANIC` if internal Rust TLS caches have already been torn down, while handle frees and `ndelta_last_error_*` getters remain safe and will not abort.

## Status codes (`ndelta_error_t`)

`ndelta_error_t` is a fixed-width `int32_t`. New codes may be added in future minor versions. `ndelta_error_message(err)` returns a static NUL-terminated summary for any code.

| Constant | Value | Meaning |
| --- | --- | --- |
| `NDELTA_OK` | `0` | Success. |
| `NDELTA_ERR_TRUNCATED` | `1` | Delta ended early (or does not match `base`). |
| `NDELTA_ERR_CORRUPT` | `2` | Malformed delta or invalid copy offset (often wrong `base`). |
| `NDELTA_ERR_TOO_LARGE` | `3` | Exceeded `max_output`, `max_memory`, or address-space limit. |
| `NDELTA_ERR_UNSUPPORTED_VERSION` | `4` | Unknown format version/tag or non-`ndelta` data. |
| `NDELTA_ERR_MISSING_FEATURE` | `5` | Delta uses a Cargo feature excluded from this build. |
| `NDELTA_ERR_NEEDS_EARLIER` | `6` | History delta requires more earlier versions than supplied. |
| `NDELTA_ERR_MISMATCH` | `7` | Trailing checksum failed (wrong `base` or damaged delta). |
| `NDELTA_ERR_INVALID_ARGUMENT` | `8` | NULL required pointer, bad enum tag, or invalid limit name/range. |
| `NDELTA_ERR_PANIC` | `9` | Internal Rust panic caught at the FFI boundary. |
| `NDELTA_ERR_OTHER` | `10` | Other error added in a newer `ndelta` release. |

## Thread-local error details

```c title="Thread-local error getters"
const char *ndelta_last_error_message(void);
const char *ndelta_last_error_missing_feature(void);
size_t      ndelta_last_error_needs_earlier(void);
```

- `ndelta_last_error_message()` never returns `NULL` (returns `""` when cleared).
- `ndelta_last_error_missing_feature()` returns the Cargo feature name (such as `"cm"` or `"zstd"`) when the last failure was `NDELTA_ERR_MISSING_FEATURE`, otherwise `NULL`.
- `ndelta_last_error_needs_earlier()` returns the minimum number of earlier versions needed when the last failure was `NDELTA_ERR_NEEDS_EARLIER`, otherwise `0`.
- **Clearing and lifetime:** any successful status-returning `ndelta_*` call clears the thread-local error for the calling thread; constructors, clones, frees, and read-only queries do not clear it on success. Returned `const char *` pointers stay valid only until the next `ndelta_*` call on the same thread or thread exit; copy the string if you need to retain it.
