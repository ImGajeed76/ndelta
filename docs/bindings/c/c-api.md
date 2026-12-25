---
title: C11 API reference
description: Reference for ndelta.h types, one-shot and reusable encode/decode functions, options, limits, inspection, histories, and ndelta_chain_t.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/bindings/c/c-api
  type: reference
  applies_to:
    - ndelta >= 0.1
    - c >= 11
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: published
  aliases:
    - ndelta.h
    - c11 api
    - ndelta c api
  prev: ./index.md
  next: ./cpp-wrapper.md
---

# C11 API reference

Include `"ndelta.h"` (C99/C11/C++ compatible, `extern "C"` guarded). Version macros: `NDELTA_VERSION_MAJOR`, `NDELTA_VERSION_MINOR`, `NDELTA_VERSION_PATCH`, plus `NDELTA_MAX_LEVEL` (`6`). Call `ndelta_version()` for the runtime version string.

## Core types

`ndelta_error_t` and `ndelta_version_kind_t` are fixed-width `int32_t` typedefs with enum constants so compiler flags such as `-fshort-enums` cannot change the ABI.

| Type | Purpose | Release with |
| --- | --- | --- |
| `ndelta_error_t` | Fixed 32-bit status code (`NDELTA_OK == 0`) | Value type |
| `ndelta_buf_t` | Owned byte buffer (`uint8_t *data; size_t len;`) | `ndelta_buf_free(&buf)` |
| `ndelta_info_t` | Header inspection metadata (`has_output_len`, `output_len`, `versions_needed`, `checked`, `features`, `features_len`) | `ndelta_info_free(&info)` |
| `ndelta_version_t` | Non-owning history entry (`kind`, `data`, `len`; `NDELTA_VERSION_DATA` or `NDELTA_VERSION_DELTA`) | Caller-owned |
| `ndelta_options_t` | Opaque encoder settings handle | `ndelta_options_free(opts)` |
| `ndelta_decode_options_t` | Opaque decoder settings handle | `ndelta_decode_options_free(opts)` |
| `ndelta_encoder_t` | Opaque reusable encoder scratch handle | `ndelta_encoder_free(enc)` |
| `ndelta_decoder_t` | Opaque reusable decoder scratch handle | `ndelta_decoder_free(dec)` |
| `ndelta_chain_t` | Opaque stateful multi-version history handle | `ndelta_chain_free(chain)` |

Empty byte slices may be passed as `(NULL, 0)`. A `NULL` pointer with non-zero length returns `NDELTA_ERR_INVALID_ARGUMENT`.

## One-shot encode and decode

```c title="One-shot signatures"
ndelta_error_t ndelta_encode(
    const uint8_t *base, size_t base_len,
    const uint8_t *new_data, size_t new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t *out
);

ndelta_error_t ndelta_decode(
    const uint8_t *base, size_t base_len,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t *out
);
```

Passing `NULL` for `opts` selects the library defaults (level 3 for encode; **unbounded** output and memory for decode). Pass `&buf` for a caller-owned `ndelta_buf_t buf` and release it with `ndelta_buf_free(&buf)` when done.

## Reusable encoder and decoder

Reuse internal scratch buffers across many small calls (one handle per concurrent caller):

```c title="Reusable handle lifecycle"
ndelta_encoder_t *ndelta_encoder_new(void);
void              ndelta_encoder_free(ndelta_encoder_t *enc);

ndelta_error_t ndelta_encoder_encode(
    ndelta_encoder_t *enc,
    const uint8_t *base, size_t base_len,
    const uint8_t *new_data, size_t new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t *out
);

ndelta_error_t ndelta_encoder_encode_history(
    ndelta_encoder_t *enc,
    const ndelta_version_t *history, size_t history_len,
    const uint8_t *new_data, size_t new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t *out
);

ndelta_decoder_t *ndelta_decoder_new(void);
void              ndelta_decoder_free(ndelta_decoder_t *dec);

ndelta_error_t ndelta_decoder_decode(
    ndelta_decoder_t *dec,
    const uint8_t *base, size_t base_len,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t *out
);

ndelta_error_t ndelta_decoder_decode_history(
    ndelta_decoder_t *dec,
    const ndelta_version_t *history, size_t history_len,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t *out
);
```

## Encode options (`ndelta_options_t`)

Create with `ndelta_options_new()` (default level 3), `ndelta_options_level(uint8_t level)` (`0..=6`, higher values clamp to `6`), or `ndelta_options_clone(opts)` (`NULL` allocates defaults). Release with `ndelta_options_free(opts)`.

### Tuning and history limits

Every `set_*` and `clear_*` function returns `ndelta_error_t`; `ndelta_options_history_window_count(opts)` returns `size_t` and accepts `NULL` (defaults).

| Function | Behavior |
| --- | --- |
| `ndelta_options_set_check(opts, enable)` | Append a 4-byte integrity check (5 bytes with tag; default `false`). |
| `ndelta_options_set_threads(opts, threads)` | Worker count (`0` = auto). |
| `ndelta_options_set_max_slowdown(opts, pct)` | Cap modeled decode time at `pct`% of the fastest candidate (clamped to `>= 100`; see [Rust options](../../reference/rust/options.md#speed-and-search-tuning)). |
| `ndelta_options_clear_max_slowdown(opts)` | Removes the slowdown cap (**unlimited**; does not restore the level default). |
| `ndelta_options_set_search_depth(opts, depth)` | Parser search multiplier (`1..=16`, clamped; default `1`). |
| `ndelta_options_set_big_streams(opts, enable)` | Allow 4 GiB container streams on 64-bit (stays at 256 MiB on 32-bit) instead of 256 MiB / 1 GiB. |
| `ndelta_options_set_history_window(opts, n)` | Max earlier versions **besides** the immediately preceding one (`0` = previous only). |
| `ndelta_options_clear_history_window(opts)` | Unlimited earlier versions (matches default). |
| `ndelta_options_set_history_bytes(opts, bytes)` | Byte cap on earlier versions besides the previous one (default 1 GiB). |
| `ndelta_options_clear_history_bytes(opts)` | Removes the byte cap (**unlimited**; does not restore 1 GiB). |
| `ndelta_options_set_history_refs(opts, refs)` | Max earlier versions named in one delta besides the previous one (default `7`). |
| `ndelta_options_clear_history_refs(opts)` | Removes the ref cap (**unlimited**; does not restore `7`). |
| `ndelta_options_history_window_count(opts)` | Total versions kept/used including the previous version (`SIZE_MAX` if unlimited). |

!!! note "What clear_* functions do"
    `ndelta_options_clear_*` functions map to passing `None` in the Rust API: they **remove the cap (unlimited)** rather than resetting a finite default like `1 GiB` (`history_bytes`) or `7` (`history_refs`). To restore a level's defaults, create a fresh `ndelta_options_level(level)`.

### Layer switches

All 14 layer switches share the signature `ndelta_error_t ndelta_options_set_<layer>(ndelta_options_t *opts, bool enable)`:

- **Containers & archives:** `containers`, `corrections`, `xz`, `zstd`, `xz_high`, `zstd_high`, `zstd_after`
- **Formats & text:** `jvm`, `fonts`, `base64`, `words`, `cm`
- **Executables:** `codesign`, `call_sites`

See [`Options` layer toggles](../../reference/rust/options.md#layer-toggles) for which levels enable each layer by default.

### Named limits

```c title="Named limit setters"
ndelta_error_t ndelta_options_set_limit(
    ndelta_options_t *opts, const char *name, uint64_t value
);
ndelta_error_t ndelta_options_clear_limit(
    ndelta_options_t *opts, const char *name
);
```

Accepts all 15 limit names from the [Limits reference](../../reference/limits.md) (such as `"suffix-array-max"`, `"suffix-array-budget"`, `"index-bits"`, `"xz-memory"`). Unknown names, out-of-range values, or clearing a non-optional limit return `NDELTA_ERR_INVALID_ARGUMENT`.

## Decode options (`ndelta_decode_options_t`)

Create with `ndelta_decode_options_new()` or `ndelta_decode_options_clone(opts)`; free with `ndelta_decode_options_free(opts)`.

| Function | Behavior |
| --- | --- |
| `ndelta_decode_options_set_max_output(opts, bytes)` | Refuse deltas rebuilding more than `bytes` (`NDELTA_ERR_TOO_LARGE`). |
| `ndelta_decode_options_set_max_memory(opts, bytes)` | Cap extra decode heap besides output/base/fixed thread state. |
| `ndelta_decode_options_clear_max_memory(opts)` | Remove the extra memory cap (unlimited, matching default). |
| `ndelta_decode_options_set_threads(opts, threads)` | Worker count (`0` = auto). |
| `ndelta_decode_options_set_stream_ahead(opts, bytes)` | Stream read-ahead cap (default 64 MiB). |
| `ndelta_decode_options_clear_stream_ahead(opts)` | Set `stream_ahead` to `None` (one extra segment per thread). |
| `ndelta_decode_options_set_xz_memory(opts, bytes)` | Multi-threaded xz rebuild memory cap (default 1 GiB). |
| `ndelta_decode_options_clear_xz_memory(opts)` | Remove the xz memory cap (**unlimited**; does not restore 1 GiB). |

For untrusted deltas, always set both `max_output` and `max_memory`. See [Decode untrusted deltas](../../how-to/untrusted-deltas.md).

## Inspection

```c title="Header inspection"
ndelta_error_t ndelta_decoded_len(
    size_t base_len, const uint8_t *delta, size_t delta_len,
    size_t *out_len
);

ndelta_error_t ndelta_inspect(
    size_t base_len, const uint8_t *delta, size_t delta_len,
    ndelta_info_t *out_info
);

ndelta_error_t ndelta_inspect_delta(
    const uint8_t *delta, size_t delta_len,
    ndelta_info_t *out_info
);
```

- `ndelta_decoded_len` returns the rebuilt length for single-base deltas or fails with `NDELTA_ERR_NEEDS_EARLIER` for multi-version histories.
- `ndelta_inspect` and `ndelta_inspect_delta` populate `*out_info` (free with `ndelta_info_free(&info)`). `has_output_len` is `false` when the rebuilt size cannot be read from the available headers alone (history deltas, base-relative core deltas when `base_len` is omitted, or a required Cargo feature compiled out).
- **No magic header caveat:** format version 1 has no magic bytes, so `ndelta_inspect_delta` returning `NDELTA_OK` does not prove arbitrary bytes are a valid delta.

## Multi-version histories and `ndelta_chain_t`

History arrays are ordered **oldest-first**. Each `ndelta_version_t` holds either full bytes (`NDELTA_VERSION_DATA`) or an earlier delta (`NDELTA_VERSION_DELTA`).

```c title="One-shot histories"
ndelta_error_t ndelta_encode_history(
    const ndelta_version_t *history, size_t history_len,
    const uint8_t *new_data, size_t new_len,
    const ndelta_options_t *opts,
    ndelta_buf_t *out
);

ndelta_error_t ndelta_decode_history(
    const ndelta_version_t *history, size_t history_len,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *opts,
    ndelta_buf_t *out
);
```

For append-only version streams, `ndelta_chain_t` keeps the active history window in memory so older deltas do not need to be replayed on every step:

```c title="Stateful Chain API"
ndelta_chain_t *ndelta_chain_new(const ndelta_options_t *opts);

ndelta_error_t ndelta_chain_after(
    const ndelta_version_t *history, size_t history_len,
    const ndelta_options_t *opts,
    const ndelta_decode_options_t *decode_opts,
    ndelta_chain_t **out_chain
);

void   ndelta_chain_free(ndelta_chain_t *chain);
size_t ndelta_chain_len(const ndelta_chain_t *chain);

ndelta_error_t ndelta_chain_push(
    ndelta_chain_t *chain,
    const uint8_t *new_data, size_t new_len,
    ndelta_buf_t *out_delta
);

ndelta_error_t ndelta_chain_read(
    ndelta_chain_t *chain,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *decode_opts,
    ndelta_buf_t *out_data
);

ndelta_error_t ndelta_chain_read_ref(
    ndelta_chain_t *chain,
    const uint8_t *delta, size_t delta_len,
    const ndelta_decode_options_t *decode_opts,
    const uint8_t **out_data, size_t *out_len
);

bool ndelta_chain_latest(
    const ndelta_chain_t *chain,
    const uint8_t **out_data, size_t *out_len
);
```

- A reader chain needs `history_window` and `history_bytes` at least as large as the writer's (or unlimited), otherwise decoding a delta that references an evicted older version fails with `NDELTA_ERR_NEEDS_EARLIER`.
- `ndelta_chain_read_ref` decodes and records the version without copying it; `*out_data` borrows the chain's stored latest version until the next mutating call on `chain` or `ndelta_chain_free()`. Either `out_data` or `out_len` may be `NULL`.
- `ndelta_chain_latest` returns `true` when the chain has at least one version (if that latest version is 0 bytes, it returns `true` with `*out_data = NULL` and `*out_len = 0`), or `false` when empty. The borrowed `*out_data` pointer remains valid until the next mutating call on `chain` or `ndelta_chain_free()`.
- Passing bytes borrowed from `ndelta_chain_latest()` back into `ndelta_chain_push()`, `ndelta_chain_read()`, or `ndelta_chain_read_ref()` on the same chain is safe: overlapping input is copied before mutating the chain.

## Errors and diagnostics

For all `ndelta_error_t` status codes, `ndelta_error_message()`, and the thread-local error detail getters (`ndelta_last_error_message()`, `ndelta_last_error_missing_feature()`, `ndelta_last_error_needs_earlier()`), see [Memory, errors, and safety](./safety-and-errors.md).
