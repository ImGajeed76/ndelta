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

Every builder method has signature `pub const fn <name>(self, value: <T>) -> Self`. Feature toggles permit or suppress optional layers; features omitted at compile time are skipped during encoding. The layer switches marked *level* are decided by the level unless set: `true` then turns the layer on at any level, `false` off at every level.

| Builder method | Default | Description |
| --- | --- | --- |
| `threads(usize)` | `0` (all cores) | Max worker threads (ignored without `std`); identical output for any count. |
| `check(bool)` | `false` | Append 5-byte integrity check of `new` (verified automatically on decode when present). |
| `history_window(Option<usize>)` | `None` (all given) | Earlier versions considered besides the one before (`Some(0)`: only the one before; `None`: all). Bounds encode time and memory; also caps `Chain` retention. |
| `history_bytes(Option<usize>)` | `Some(1 << 30)` (1 GiB) | Max total bytes of earlier versions considered besides the one before, nearest first (`Some(0)`: only the one before; `None`: unlimited). Bounds encode memory; also caps `Chain` retention. |
| `history_refs(Option<usize>)` | `Some(7)` | Max earlier versions a delta may name besides the one before (`Some(0)`: none; `None`: unlimited). Bounds joined-encode cost and per-copy overhead. |
| `limits(&'static Limits)` | `Limits::new()` | The encoder's size and memory limits (see [`Limits`](#limits)), by reference: a `static` for fixed limits (`Limits` builds in `const`), `Box::leak` for ones read at run time. |
| `search_depth(u8)` | `1` | The parser searches this many times as far (1–16): more index ways and suffix array candidates, longer matches before stopping; encodes up to that many times as long, decodes as fast. |
| `max_slowdown(Option<u16>)` | the level's: `125` at levels 1–3, `150` at 4, `400` at 5, `1000` at 6 | Cap on modelled decoding time, percent of the fastest candidate's (at least `100`; `None`: no cap). The cap only refuses: levels 1–3 also price a slower coding against its size, and that price stays. Size first at any decoding cost: level 5 or 6 with `None`. It applies to the level's own codings; lower levels' bodies keep their own caps, so passing the level's default changes nothing. |
| `big_streams(bool)` | `false` | Container streams up to 4 GiB of plain text, 4 GiB in all (else 256 MiB and 1 GiB); more memory when encoding and decoding. |
| `containers(bool)` | *level*: from level 2 (executables from 3) | Gzip, zip, PNG, PDF stream expansion (`containers` feature); `true` works from level 1 (level 0 writes raw operations only). |
| `corrections(bool)` | `true` | Permit non-zlib deflate rebuild via corrections (`corrections` feature). |
| `xz(bool)` | `true` | Permit xz expansion (`xz` feature; at level 6, or wherever `xz_high(true)`). |
| `xz_high(bool)` | *level*: level 6 | xz streams rebuilt at the xz tools' slow presets (requires `xz(true)` and containers). |
| `zstd(bool)` | `true` | Permit zstd tool frames (zstd levels 3–4; 16–21 with `zstd_high(true)`; `zstd` feature). |
| `zstd_high(bool)` | `level >= 6` | Enable zstd levels 16–21 below level 6, or disable at level 6 when `false` (requires `zstd(true)`). |
| `jvm(bool)` | `true` | Permit DEX and Java class renumbering (`jvm` feature). |
| `fonts(bool)` | *level*: from level 3 | TrueType `glyf`/`loca` outline transforms (`fonts` feature). |
| `codesign(bool)` | *level*: from level 3 | Mach-O page hashes left out and recomputed by the decoder (filter 8); where set at levels 0–2, taken by size alone. |
| `call_sites(bool)` | *level*: from level 3 | Executables' call-site tables coded against the base's. |
| `zstd_after(bool)` | *level*: level 2 | One zstd frame compressed after the base for mostly new binary data, where clearly smaller (`zstd` feature; up to `Limits::zstd_after_max`); `true` works from level 1. |
| `base64(bool)` | *level*: from level 2 | Long base64 runs decoded before the delta (`base64` feature; tried as `Limits::base64_share` says). |
| `words(bool)` | `level >= 5` | Permit base-vocabulary text rewriting at levels 5–6 (`words` feature). |
| `cm(bool)` | `true` | Permit context-mixing literals at level 6 (`cm` feature). |

## `Limits`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`Limits::new()`). Every limit bounds encoding time or memory; none is needed by the format. Each has a range (`Limit::range`, two narrower on 32-bit targets); builders clamp into it (taking `None` for no limit where marked), and `pub fn set(self, name: &str, value: Option<u64>) -> Result<Self, LimitError>` refuses values outside it (`LimitError::Unknown`, `OutOfRange`, `NotRemovable`). `Limits::ALL: &[Limit]` lists each name, default, range, whether it is a size, and whether `None` is taken. Sizes are kept in whole KiB, the suffix array's bound in whole MiB.

| Builder method (`set` name) | Default | Range | Bounds |
| --- | --- | --- | --- |
| `suffix_array_max(usize)` (`suffix-array-max`) | 256 MiB | 1 MiB – 1 GiB (kept as at most 1023 MiB) | Levels 4–6: suffix array over base and new data together up to this size (about 10 bytes of memory per byte at its peak). |
| `suffix_array_budget(Option<usize>)` (`suffix-array-budget`) | 96 MiB | any, `None` | Inside an expanded layer: the suffix array covers the input's size plus this. |
| `index_bits(u32)` (`index-bits`) | 26 | 16 – 30 (32-bit: 26) | Hashed index tables hold `2^N` positions (4 bytes each); larger inputs are indexed more sparsely from twice that size. |
| `stream_window(Option<usize>)` (`stream-window`) | 2 GiB | ≥ 1 MiB, `None` | Stream encoder: base indexed whole up to this size, else a window this large around the new data. |
| `stream_segment_log(u32)` (`stream-segment-log`) | 23 (8 MiB) | 16 – 30 (32-bit: 26) | Stream encoder: segments of `2^N` bytes; new data under two segments is coded in memory. |
| `archive_stream_from(Option<usize>)` (`archive-stream-from`) | 1 GiB | any, `None` (never) | Archives in memory this large with a changed entry the stream encoder can group are coded by it. |
| `one_stream_max(Option<usize>)` (`one-stream-max`) | 32 MiB | any, `None` | Binary data up to this size may be parsed as one stream (decodes on one thread). |
| `self_stream_max(Option<usize>)` (`self-stream-max`) | 8 MiB | any, `None` | Level 3: self-repeating binary data up to this size as one stream. |
| `random_parse_max(Option<usize>)` (`random-parse-max`) | 8 MiB | any, `None` | Levels 5–6: random-looking data the base does not match is searched in full up to this size. |
| `archive_max_plain(u64)` (`archive-max-plain`) | 2 GiB | 0 – 4 GiB | Stream encoder: changed zip entries expanded up to this plain size (about 4 bytes of memory per byte). |
| `corrections_full_max(Option<usize>)` (`corrections-full-max`) | 8 MiB | any, `None` | Non-zlib deflate streams up to this plain size get the best three settings coded in full and loose following. |
| `deflate_analysis_max(Option<usize>)` (`deflate-analysis-max`) | 256 MiB | any, `None` | Deflate streams beyond this plain size get only zlib's settings read from the stream (no recipe search, following or corrections); at the default only big streams are larger. |
| `xz_memory(Option<usize>)` (`xz-memory`) | 1 GiB | any, `None` | Memory for more threads when rebuilding xz streams (about 700 MiB a thread at the high presets); same output on any count. |
| `zstd_after_max(Option<usize>)` (`zstd-after-max`) | 8 MiB | any, `None` (up to the zstd encoder's 1 GiB) | The zstd frame after the base is tried for base and new data up to this size (about 0.2 s per MiB). |
| `base64_share(Option<usize>)` (`base64-share`) | 32 | ≥ 1, `None` | Base64 layer tried where base64 runs are at least `1/N` of the new data (and 4 KiB). |

## `DecodeOptions`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`DecodeOptions::new()`).

| Method | Default | Description |
| --- | --- | --- |
| `pub const fn new() -> Self` | — | Default settings. |
| `pub const fn max_output(self, bytes: usize) -> Self` | `usize::MAX` | Cap output and rebuilt history versions at `bytes` (`Error::TooLarge`). |
| `pub const fn threads(self, threads: usize) -> Self` | `0` (adaptive, up to all cores) | Max worker threads (ignored without `std`). |
| `pub const fn stream_ahead(self, bytes: Option<usize>) -> Self` | 64 MiB | Decoded bytes a stream decoder holds ahead of its writing, beyond a segment a thread (at least one segment; `None`: a segment more a thread). More can keep many cores busy at that much more memory. |
| `pub const fn xz_memory(self, bytes: Option<usize>) -> Self` | 1 GiB | Memory for more threads rebuilding xz streams (`None`: any); same output on any count. |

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
