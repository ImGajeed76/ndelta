---
title: Functions, Encoder/Decoder, and streaming
description: Reference for ndelta's one-shot encode/decode functions, reusable Encoder and Decoder structs, and std streaming functions.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust/functions
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: published
  aliases:
    - ndelta encode_with
    - ndelta decode_with
    - encoder decoder
    - encode_stream
    - decode_stream
  prev: ../rust-api.md
  next: ./options.md
---

# Functions, `Encoder`/`Decoder`, and streaming

## One-shot encoding and decoding

All five in-memory functions work in `no_std` + `alloc` builds. `encode`, `encode_with`, `decode`, and `decode_with` accept either a single base (`&[u8]`, `&Vec<u8>`) or a version history (`&[Version]`) through the sealed [`Base`](./histories.md#base-sealed-trait) trait.

| Function | Signature | Description |
| --- | --- | --- |
| `encode` | `fn encode<B: Base + ?Sized>(base: &B, new: &[u8]) -> B::Encoded` | Encode `new` against `base` with default `Options` (level 3). Returns `Vec<u8>` for a single base or `Result<Vec<u8>, Error>` for a history. |
| `encode_with` | `fn encode_with<B: Base + ?Sized>(base: &B, new: &[u8], options: Options) -> B::Encoded` | Encode `new` against `base` with custom [`Options`](./options.md#options). |
| `encode_with_mut` | `fn encode_with_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Vec<u8>` | Single-base `encode_with` that applies executable/table filters in place without copying `base` or `new`, restoring both slices before returning. |
| `decode` | `fn decode<B: Base + ?Sized>(base: &B, delta: &[u8]) -> Result<Vec<u8>, Error>` | Rebuild `new` from `base` and `delta` with default `DecodeOptions` (unlimited output and memory). |
| `decode_with` | `fn decode_with<B: Base + ?Sized>(base: &B, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error>` | Rebuild `new` with custom [`DecodeOptions`](./options.md#decodeoptions). Always use this for untrusted deltas. |

```rust
use ndelta::{DecodeOptions, Options};

let delta: Vec<u8> = ndelta::encode_with(&base, &new, Options::level(3).check(true));
let opts = DecodeOptions::new()
    .max_output(10 << 20)
    .max_memory(Some(64 << 20));
let rebuilt: Vec<u8> = ndelta::decode_with(&base, &delta, opts)?;
assert_eq!(rebuilt, new);
```

## `Encoder` and `Decoder`

`Encoder` and `Decoder` hold reusable model tables and scratch buffers across calls. Both implement `Debug`, `Default`, `Send`, and `Sync`. Because encoding and decoding take `&mut self`, keep one instance per worker thread (or wrap in a `Mutex`).

```rust
impl Encoder {
    pub fn new() -> Self;
    pub fn encode_into<B: Base + ?Sized>(
        &mut self,
        base: &B,
        new: &[u8],
        options: Options,
        out: &mut Vec<u8>,
    ) -> Result<(), Error>;
}

impl Decoder {
    pub fn new() -> Self;
    pub fn decode_into<B: Base + ?Sized>(
        &mut self,
        base: &B,
        delta: &[u8],
        options: DecodeOptions,
        out: &mut Vec<u8>,
    ) -> Result<(), Error>;
}
```

- `Encoder::encode_into` overwrites `out` with the delta while reusing its allocated capacity, clearing `out` if encoding a history returns an `Error`.
- `Decoder::decode_into` overwrites `out` with the rebuilt bytes while reusing its allocated capacity, clearing `out` on any `Error`.

```rust
use ndelta::{DecodeOptions, Decoder};

let mut decoder = Decoder::new();
let mut out = Vec::new();
let opts = DecodeOptions::new().max_output(10 << 20).max_memory(Some(64 << 20));

for (base, delta) in pairs {
    decoder.decode_into(base, delta, opts, &mut out)?;
    handle(&out);
}
```

## Streaming (`std` feature)

Streaming functions require the `std` Cargo feature and take a single `base: &[u8]` (which can be a read-only or private copy-on-write memory map on 64-bit platforms). Types `Read`, `Write`, and `io::Result` are from `std::io`.

| Function | Signature | Description |
| --- | --- | --- |
| `encode_stream` | `fn encode_stream(base: &[u8], new: impl Read, new_len: u64, out: impl Write, options: Options) -> io::Result<u64>` | Stream `new` (exact `new_len` bytes) in segments (default 8 MiB, [`Limits::stream_segment_log`](../limits.md)) to `out`, indexing bases larger than [`Limits::stream_window`](../limits.md) (default 2 GiB) one window at a time. Returns delta bytes written. |
| `decode_stream` | `fn decode_stream(base: &[u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Stream-decode single-base `delta` to `out`, returning rebuilt bytes written. Copies `base` internally when decoding filtered deltas. |
| `decode_stream_mut` | `fn decode_stream_mut(base: &mut [u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Like `decode_stream`, rewriting and restoring `base` in place for filtered deltas without copying. Requires an owned buffer or private copy-on-write mapping (`MAP_PRIVATE`, never `MAP_SHARED`). |

### Streaming rules and error handling

- **In-memory threshold:** When `new_len` is shorter than two segments (**16 MiB** at the default `stream_segment_log = 23`), `encode_stream` encodes in memory with normal layers. Larger inputs skip whole-file executable filters and non-zip container layers (changed zip entries up to [`Limits::archive_max_plain`](../limits.md) still expand from level 2, or level 1 with `.containers(true)`; level 0 writes segmented level-1 deltas without container expansion).
- **Exact length check:** `encode_stream` returns `io::ErrorKind::UnexpectedEof` if `new` yields fewer than `new_len` bytes.
- **Wrapping `ndelta::Error`:** `decode_stream` and `decode_stream_mut` wrap delta errors (`Error::TooLarge`, `Error::Mismatch`, `Error::Corrupt`, etc.) inside `io::Error` with `io::ErrorKind::InvalidData`. Inspect the inner cause via `err.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>())`.
- **Late `--check` verification:** Stream decoders write output bytes as segments finish and verify a `--check` checksum at the end. Stage streamed output to a temporary file and discard it on error.
