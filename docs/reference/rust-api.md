---
title: Rust API reference
description: Public functions, structs, options, error variants, and traits of the ndelta Rust crate.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust-api
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 8m
  status: draft
  aliases:
    - rust api
    - ndelta crate
    - ndelta options
    - ndelta error
  prev: ./cli.md
  next: ./cargo-features.md
---

# Rust API reference

All items are exported at the crate root (`ndelta::*`). Pure Rust (1.92+, edition 2024, zero external dependencies); `no_std` with `alloc` unless marked **`std`**.

## Functions

| Function | Signature | Description |
| --- | --- | --- |
| `encode` | `fn encode<B: Base + ?Sized>(base: &B, new: &[u8]) -> B::Encoded` | Encode `new` against `base` (default `Options`). Returns `Vec<u8>` (single base) or `Result<Vec<u8>, Error>` (history). |
| `encode_with` | `fn encode_with<B: Base + ?Sized>(base: &B, new: &[u8], options: Options) -> B::Encoded` | Encode `new` against `base` with `options`. |
| `encode_with_mut` | `fn encode_with_mut(base: &mut [u8], new: &mut [u8], options: Options) -> Vec<u8>` | Single-base `encode_with`; rewrites executable/table filters in place without copying inputs, restoring both slices before return. |
| `decode` | `fn decode<B: Base + ?Sized>(base: &B, delta: &[u8]) -> Result<Vec<u8>, Error>` | Rebuild `new` from `base` and `delta` (default `DecodeOptions`). |
| `decode_with` | `fn decode_with<B: Base + ?Sized>(base: &B, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error>` | Rebuild `new` with `options`. |
| `decoded_len` | `fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error>` | Rebuilt byte length from headers without decoding; `Error::NeedsEarlier` for multi-version deltas. |
| `history_window` | `const fn history_window(options: Options) -> usize` | Recent versions `encode_with` can inspect (`usize::MAX` by default, or `n + 1` with `Options::history_window(Some(n))`); encoding is also bounded by `Options::history_bytes`, and omitting older whole versions leaves output unchanged. |

### Streaming functions (`std` feature)

Types `io::Read`, `io::Write`, and `io::Result` are from `std::io`.

| Function | Signature | Description |
| --- | --- | --- |
| `encode_stream` | `fn encode_stream(base: &[u8], new: impl Read, new_len: u64, out: impl Write, options: Options) -> io::Result<u64>` | Stream `new` (exact `new_len`) in 8 MiB windows to `out` (indexing bases > 2 GiB in 2 GiB windows); returns delta bytes written. `new_len` < 16 MiB encodes in memory; larger inputs skip whole-file archive/executable layers. `UnexpectedEof` if `new` ends early. |
| `decode_stream` | `fn decode_stream(base: &[u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Stream-decode single-base `delta` to `out`; returns rebuilt bytes. Copies `base` for filtered deltas. Delta errors wrap `ndelta::Error` in `io::ErrorKind::InvalidData`. |
| `decode_stream_mut` | `fn decode_stream_mut(base: &mut [u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Like `decode_stream`, rewriting and restoring `base` in place for filtered deltas without copying. Requires an owned buffer or private copy-on-write mapping (`MAP_PRIVATE`, never `MAP_SHARED`). |

## `Options`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`Options::level(3)`).

- `pub const MAX_LEVEL: u8 = 6`
- `pub const fn level(level: u8) -> Self` — Levels `0`..=`6` (`> 6` clamps to `6`).

Every builder method has signature `pub const fn <name>(self, value: <T>) -> Self`. Feature toggles permit or suppress optional layers where they run; features omitted at compile time are skipped during encoding.

| Builder method | Default | Description |
| --- | --- | --- |
| `threads(usize)` | `0` (all cores) | Max worker threads (ignored without `std`); identical output for any count. |
| `check(bool)` | `false` | Append 5-byte integrity check of `new` (verified automatically on decode when present). |
| `history_window(Option<usize>)` | `None` (all given) | Earlier versions considered besides the one before (`Some(0)`: only the one before; `None`: all). Bounds encode time and memory; also caps `Chain` retention. |
| `history_bytes(Option<usize>)` | `Some(1 << 30)` (1 GiB) | Max total bytes of earlier versions considered besides the one before, nearest first (`Some(0)`: only the one before; `None`: unlimited). Bounds encode memory; also caps `Chain` retention. |
| `history_refs(Option<usize>)` | `Some(7)` | Max earlier versions a delta may name besides the one before (`Some(0)`: none; `None`: unlimited). Bounds joined-encode cost and per-copy overhead. |
| `containers(bool)` | `true` | Permit gzip, zip, PNG, PDF stream expansion (`containers` feature). |
| `corrections(bool)` | `true` | Permit non-zlib deflate rebuild via corrections (`corrections` feature). |
| `xz(bool)` | `true` | Permit xz expansion (`xz` feature; level 6, or levels 4–5 with `xz_high(true)`). |
| `xz_high(bool)` | `level >= 6` | Enable xz at levels 4–5, or disable at level 6 when `false` (requires `xz(true)`). |
| `zstd(bool)` | `true` | Permit zstd tool frames (zstd levels 3–4; 16–21 with `zstd_high(true)`; `zstd` feature). |
| `zstd_high(bool)` | `level >= 6` | Enable zstd levels 16–21 below level 6, or disable at level 6 when `false` (requires `zstd(true)`). |
| `jvm(bool)` | `true` | Permit DEX and Java class renumbering (`jvm` feature). |
| `fonts(bool)` | `true` | Permit TrueType `glyf`/`loca` outline transforms (`fonts` feature). |
| `base64(bool)` | `true` | Permit long base64 run decoding from level 2 (`base64` feature). |
| `words(bool)` | `level >= 5` | Permit base-vocabulary text rewriting at levels 5–6 (`words` feature). |
| `cm(bool)` | `true` | Permit context-mixing literals at level 6 (`cm` feature). |

## `DecodeOptions`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`DecodeOptions::new()`).

| Method | Default | Description |
| --- | --- | --- |
| `pub const fn new() -> Self` | — | Default settings. |
| `pub const fn max_output(self, bytes: usize) -> Self` | `usize::MAX` | Cap output and rebuilt history versions at `bytes` (`Error::TooLarge`). |
| `pub const fn threads(self, threads: usize) -> Self` | `0` (adaptive, up to all cores) | Max worker threads (ignored without `std`). |

## `Encoder` and `Decoder`

Reusable per-thread state (`Debug`, `Default`) retaining model tables and scratch memory across calls.

| Type | Methods | Notes |
| --- | --- | --- |
| `Encoder` | `fn new() -> Self`<br>`fn encode_into<B: Base + ?Sized>(&mut self, base: &B, new: &[u8], options: Options, out: &mut Vec<u8>) -> Result<(), Error>` | Replaces `out` with delta; clears on history error. |
| `Decoder` | `fn new() -> Self`<br>`fn decode_into<B: Base + ?Sized>(&mut self, base: &B, delta: &[u8], options: DecodeOptions, out: &mut Vec<u8>) -> Result<(), Error>` | Replaces `out` while reusing capacity; clears on error. |

## `Base`, `Version`, and `Chain`

### `Base` (sealed trait)

Impls: single bases (`[u8]`, `Vec<u8>`, `[u8; N]`; `Encoded = Vec<u8>`) and histories (`[Version<'_>]`, `Vec<Version<'_>>`, `[Version<'_>; N]`; `Encoded = Result<Vec<u8>, Error>`).

### `Version<'a>`

`Clone`, `Copy`, `Debug`.

```rust
pub enum Version<'a> {
    Data(&'a [u8]),
    Delta(&'a [u8]),
}
```

Passed oldest first; each `Version::Delta` rebuilds from preceding entries.

### `Chain`

Stateful multi-version encoder/decoder (`Clone`, `Debug`) retaining earlier versions allowed by `Options::history_window` and `Options::history_bytes` without rebuilding earlier deltas. A reader needs limits at least as large as the encoder's (or `None`), or `read` returns `Error::NeedsEarlier`.

| Method | Signature | Description |
| --- | --- | --- |
| `new` | `fn new(options: Options) -> Self` | Empty history. |
| `after` | `fn after(history: &[Version], options: Options, decode: DecodeOptions) -> Result<Self, Error>` | Continue `history`, rebuilding only the retained versions once. |
| `push` | `fn push(&mut self, new: &[u8]) -> Vec<u8>` | Encode `new` against retained versions and append it. |
| `read` | `fn read(&mut self, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error>` | Decode `delta` against retained versions and append rebuilt version. |

## `Error`

`#[non_exhaustive]`, `Clone`, `Copy`, `Debug`, `PartialEq`, `Eq`, `Display`, `core::error::Error`.

| Variant | Meaning |
| --- | --- |
| `Truncated` | Delta ended early (or wrong `base`). |
| `Corrupt` | Malformed delta or wrong `base`. |
| `TooLarge` | Output or allocation exceeds `max_output` or address space. |
| `UnsupportedVersion` | Unknown format version byte or non-ndelta data. |
| `MissingFeature(&'static str)` | Decode (or history rebuild) encountered a layer whose [Cargo feature](./cargo-features.md) was omitted at compile time: `"containers"`, `"corrections"`, `"xz"`, `"zstd"`, `"jvm"`, `"fonts"`, `"base64"`, `"words"`, or `"cm"`. |
| `NeedsEarlier(usize)` | Delta requires this count of earlier versions (`history.len()`). |
| `Mismatch` | Integrity check failed (`Options::check`; wrong base or damaged delta). Stream decoders report after writing bytes. |
