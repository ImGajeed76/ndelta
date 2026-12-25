---
title: Error, Info, and inspection
description: Reference for ndelta::inspect, inspect_delta, decoded_len, Info, and all ndelta::Error variants.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust/errors-and-info
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - ndelta error
    - ndelta info
    - ndelta inspect
    - inspect_delta
    - decoded_len
  prev: ./histories.md
  next: ../limits.md
---

# `Error`, `Info`, and inspection

## Header inspection

Three functions inspect delta headers without decoding the payload.

| Function | Signature | `output_len` behavior |
| --- | --- | --- |
| `inspect` | `fn inspect(base_len: usize, delta: &[u8]) -> Result<Info, Error>` | `Some(len)` for single-base deltas (unless a required Cargo feature was compiled out); `None` for multi-version histories. |
| `inspect_delta` | `fn inspect_delta(delta: &[u8]) -> Result<Info, Error>` | `Some(len)` when recorded in headers (containers, DEX/class container remaps, fonts, base64, standalone zstd, or Mach-O/call-site filters wrapping one of those); `None` for core/raw/splice/word/filter deltas and histories. |
| `decoded_len` | `fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error>` | Returns the exact rebuilt length for single-base deltas, or `Err(Error::NeedsEarlier(n))` for multi-version histories. |

### `Info`

Returned by `inspect` and `inspect_delta`. Derives `Clone`, `Debug`, `PartialEq`, `Eq`, and is marked `#[non_exhaustive]`:

```rust
#[non_exhaustive]
pub struct Info {
    /// None if history is needed, a feature is missing, or base_len was omitted
    /// on a base-relative delta.
    pub output_len: Option<usize>,
    /// 1 for single-base deltas, N for multi-version history deltas.
    pub versions_needed: usize,
    /// True if the delta carries a 4-byte integrity checksum (5 bytes with tag).
    pub checked: bool,
    /// Outer header Cargo features required (outermost first).
    pub features: Vec<&'static str>,
}
```

```rust
let info = ndelta::inspect_delta(&delta)?;
if info.versions_needed > 1 {
    // fetch earlier versions before decoding
}
```

!!! warning "Inspection limits"
    - **Not a base or checksum check:** `inspect`, `inspect_delta`, and `decoded_len` read headers only; they do not verify that `base` matches or check `--check`.
    - **No magic header:** Format version 1 has no magic bytes, so arbitrary input may parse as a splice when `base_len` is omitted (`inspect_delta`). Returning `Ok` does not prove a file is a valid delta for a given base.
    - **Outer headers only:** `Info::features` reports outer header layers (including the word layer's inner core delta) and segmented archive entries, not layers nested inside font, base64, or container deltas or the call-site layer's rows. A decoder lacking a nested feature returns `Error::MissingFeature` during decode.

## `Error`

`#[non_exhaustive]`, implementing `Clone`, `Copy`, `Debug`, `PartialEq`, `Eq`, `Display`, and `core::error::Error`.

| Variant | When it occurs | Typical handling |
| --- | --- | --- |
| `Truncated` | Delta ended unexpectedly before completing a header or stream (or wrong `base`). | Reject or re-fetch damaged/partial delta. |
| `Corrupt` | Malformed wire encoding or invalid copy offset (often caused by wrong `base`). | Verify base version and delta integrity. |
| `TooLarge` | Rebuilt output exceeds `DecodeOptions::max_output`, extra memory exceeds `DecodeOptions::max_memory`, or a format/32-bit address-space limit is exceeded. | Reject untrusted delta, or raise caps if trusted. |
| `UnsupportedVersion` | Unknown format version/tag byte or non-`ndelta` data. | Reject non-delta input or upgrade decoder for newer format versions. |
| `MissingFeature(&'static str)` | Decoding or history rebuild hit a layer whose [Cargo feature](../cargo-features.md) was compiled out (`"containers"`, `"corrections"`, `"xz"`, `"zstd"`, `"jvm"`, `"fonts"`, `"base64"`, `"words"`, or `"cm"`). | Rebuild decoder with the named feature, or disable the matching flag on the encoder. |
| `NeedsEarlier(usize)` | Delta requires at least this many earlier versions (`history.len()`). | Supply more earlier versions (or increase `Chain` retention) and retry. |
| `Mismatch` | `--check` checksum failed (wrong `base` or corrupted delta). Stream decoders report this after writing bytes. | Discard any staged output and reject the delta or base. |

### Extracting `Error` from streaming decoders

`decode_stream` and `decode_stream_mut` return `std::io::Result<u64>` and wrap `ndelta::Error` inside `io::ErrorKind::InvalidData`:

```rust
match ndelta::decode_stream(&base, &mut delta_reader, &mut out, dec_opts) {
    Ok(written) => println!("decoded {written} bytes"),
    Err(err) => {
        if let Some(ndelta_err) = err.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()) {
            eprintln!("delta error: {ndelta_err}");
        } else {
            eprintln!("I/O error: {err}");
        }
    }
}
```
