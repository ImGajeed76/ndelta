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
  next: ./limits.md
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
| `inspect` | `fn inspect(base_len: usize, delta: &[u8]) -> Result<Info, Error>` | Header-only metadata report ([`Info`](#info)): rebuilt length (if known without decoding), `versions_needed`, `checked`, and outer `features`. |
| `inspect_delta` | `fn inspect_delta(delta: &[u8]) -> Result<Info, Error>` | Like `inspect`, without needing `base_len`: `output_len` is `Some` when recorded in the header (containers, DEX/class container remaps, fonts, base64, standalone zstd, or Mach-O/call-site filters wrapping one of those) and `None` otherwise. Because format version 1 has no magic header, arbitrary bytes may parse as a splice without `base_len`, so `Ok` does not prove a file is a valid delta for a given base. |
| `history_window` | `const fn history_window(options: Options) -> usize` | Recent versions `encode_with` can inspect (`usize::MAX` by default, or `n + 1` with `Options::history_window(Some(n))`); encoding is also bounded by `Options::history_bytes`, and omitting older whole versions leaves output unchanged. |

### `Info`

Returned by `ndelta::inspect(base_len, delta)` and `ndelta::inspect_delta(delta)`. `#[non_exhaustive]`, `Clone`, `Debug`, `PartialEq`, `Eq`:

```rust
#[non_exhaustive]
pub struct Info {
    pub output_len: Option<usize>,       // None if history is needed, build lacks a feature, or base_len was omitted on a base-relative delta
    pub versions_needed: usize,          // 1 for single-base, N for history deltas
    pub checked: bool,                   // true if delta carries a 4-byte integrity checksum (5 bytes with tag)
    pub features: Vec<&'static str>,     // outer header Cargo features required (outermost first)
}
```

`inspect` validates headers without decoding and does not check whether `base` matches or verify `--check`. `Info::features` reports outer header layers (including the word layer's inner core delta) and segmented archive entries, not layers nested inside font, base64, or container deltas or the call-site layer's rows; a decoder lacking a nested feature returns `Error::MissingFeature` when decoding it.

### Streaming functions (`std` feature)

Types `io::Read`, `io::Write`, and `io::Result` are from `std::io`.

| Function | Signature | Description |
| --- | --- | --- |
| `encode_stream` | `fn encode_stream(base: &[u8], new: impl Read, new_len: u64, out: impl Write, options: Options) -> io::Result<u64>` | Stream `new` (exact `new_len`) in segments (default 8 MiB, `Limits::stream_segment_log`) to `out`, indexing bases larger than `Limits::stream_window` (default 2 GiB) one window at a time; returns delta bytes written. `new_len` shorter than two segments (default 16 MiB) encodes in memory; larger inputs skip whole-file archive/executable layers (changed zip entries up to `Limits::archive_max_plain` still expand from level 2, or level 1 with `.containers(true)`; level 0 writes segmented level-1 deltas without container expansion). `UnexpectedEof` if `new` ends early. |
| `decode_stream` | `fn decode_stream(base: &[u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Stream-decode single-base `delta` to `out`; returns rebuilt bytes. Copies `base` for filtered deltas. Delta errors wrap `ndelta::Error` in `io::ErrorKind::InvalidData`. |
| `decode_stream_mut` | `fn decode_stream_mut(base: &mut [u8], delta: impl Read, out: impl Write, options: DecodeOptions) -> io::Result<u64>` | Like `decode_stream`, rewriting and restoring `base` in place for filtered deltas without copying. Requires an owned buffer or private copy-on-write mapping (`MAP_PRIVATE`, never `MAP_SHARED`). |

## `Options`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`Options::new()`, level 3).

- `pub const MAX_LEVEL: u8 = 6`
- `pub const fn new() -> Self`: Default options (`Options::level(3)`).
- `pub const fn level(level: u8) -> Self`: Levels `0`..=`6` (`> 6` clamps to `6`).

Every builder method has signature `pub const fn <name>(self, value: <T>) -> Self`. Feature toggles permit or suppress optional layers; features omitted at compile time are skipped during encoding. The layer switches marked *level* are decided by the level unless set: `true` then turns the layer on at any level, `false` off at every level.

| Builder method | Default | Description |
| --- | --- | --- |
| `threads(usize)` | `0` (all cores) | Max worker threads (ignored without `std`); identical output for any count. |
| `check(bool)` | `false` | Append a 4-byte integrity checksum (XXH64's low 32 bits, 5 bytes with its 1-byte tag) of `new`, verified automatically on decode when present. |
| `history_window(Option<usize>)` | `None` (all given) | Earlier versions considered besides the one before (`Some(0)`: only the one before; `None`: all). Bounds encode time and memory; also caps `Chain` retention. |
| `history_bytes(Option<usize>)` | `Some(1 << 30)` (1 GiB) | Max total bytes of earlier versions considered besides the one before, nearest first (`Some(0)`: only the one before; `None`: unlimited). Bounds encode memory; also caps `Chain` retention. |
| `history_refs(Option<usize>)` | `Some(7)` | Max earlier versions a delta may name besides the one before (`Some(0)`: none; `None`: unlimited). Bounds joined-encode cost and per-copy overhead. |
| `limits(Limits)` | `Limits::new()` | Encoder size and memory limits (see [`Limits`](#limits-limit-and-limiterror)), passed by value. |
| `search_depth(u8)` | `1` | Parser searches this many times as far (`1`-`16`, clamped): more index ways and suffix-array candidates, longer matches before stopping; encodes up to that many times as long, decodes as fast. |
| `max_slowdown(Option<u16>)` | `-1` to `-3`: `125`, `-4`: `150`, `-5`: `400`, `-6`: `1000` | Cap on modelled decoding time, percent of the fastest candidate (`>= 100`, clamped; `None`: no cap). Levels 1-3 still price slower codings against size; for size first at any decode cost, use level 5 or 6 with `None`. Does not limit archive expansion, the font layer, or level 6 binary context mixing. Passing a level's default leaves output unchanged. |
| `big_streams(bool)` | `false` | Container streams up to 4 GiB of plain text, 4 GiB in all (else 256 MiB and 1 GiB; 32-bit stays 256 MiB); more memory when encoding and decoding. Bypasses `Limits::archive_stream_from`. |
| `containers(bool)` | *level*: from level 2 (executables from 3) | Gzip, zip, PNG, PDF stream expansion (`containers` feature); `true` works from level 1 (level 0 writes raw operations only). |
| `corrections(bool)` | `true` | Permit non-zlib deflate rebuild via corrections (`corrections` feature). |
| `xz(bool)` | `true` | Permit recognized xz stream expansion (`xz` feature; at level 6, or wherever `xz_high(true)`). |
| `xz_high(bool)` | *level*: level 6 | xz streams rebuilt at the xz tools' slow presets (requires `xz(true)` and containers). |
| `zstd(bool)` | `true` | Permit pipe-written zstd tool frames (zstd levels 3-4; 16-21 with `zstd_high(true)`; `zstd` feature) and standalone `zstd_after` frames. |
| `zstd_high(bool)` | *level*: level 6 | Enable pipe-written zstd levels 16-21 below level 6, or disable at level 6 when `false` (requires `zstd(true)` and containers). |
| `jvm(bool)` | `true` | Permit DEX and Java class renumbering (`jvm` feature). |
| `fonts(bool)` | *level*: from level 3 | TrueType `glyf`/`loca` outline transforms (`fonts` feature). |
| `codesign(bool)` | *level*: from level 3 | Mach-O page hashes left out and recomputed by the decoder; where set at levels 0-2, taken by size alone. |
| `call_sites(bool)` | *level*: from level 3 | Executables' call-site tables coded against the base's. |
| `zstd_after(bool)` | *level*: level 2 | One zstd frame compressed after the base for mostly new binary data, where clearly smaller (`zstd` feature; up to `Limits::zstd_after_max`); `true` works from level 1. |
| `base64(bool)` | *level*: from level 2 | Long base64 runs decoded before the delta (`base64` feature; tried as `Limits::base64_share` says). |
| `words(bool)` | *level*: from level 5 | Base-vocabulary text rewriting (`words` feature); `true` enables it at levels 1-4 (level 0 writes raw operations only), `false` disables it at levels 5-6. |
| `cm(bool)` | `true` | Permit context-mixing literals at level 6 (`cm` feature). |

## `Limits`, `Limit`, and `LimitError`

`Limits` implements `Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, and `Default` (`Limits::new()`). Every limit bounds encoding time or memory; none is needed by the format. See [Limits and how to change them](./limits.md) for what each limit protects and when to raise or lower it.

`Options::limits` takes `Limits` by value (`Limits::new()` and all builders are `const`):

```rust
use ndelta::{Limits, Options};

let limits = Limits::new()
    .suffix_array_max(64 << 20)
    .index_bits(22);

let options = Options::level(5).limits(limits);
```

For runtime config, call `pub fn set(self, name: &str, value: Option<u64>) -> Result<Self, LimitError>` and pass the resulting `Limits` value directly to `Options::limits`. `set` takes a pre-parsed byte count or number (`Option<u64>`); the crate does not expose a `NAME=VALUE` or `K`/`M`/`G`/`T` string parser (use `Limits::ALL` to drive your own parser if needed).

Const builders clamp into each limit's range; `set` refuses values outside it. Sizes are kept in whole KiB (rounded down), `suffix_array_max` in whole MiB; the encoder also uses `one_stream_max`, `self_stream_max`, and `random_parse_max` in whole MiB (rounded down).

| Builder method (`set` name) | Default | Range |
| --- | --- | --- |
| `suffix_array_max(usize)` (`suffix-array-max`) | `256 MiB` | `1 MiB`-`1 GiB` (stored ≤ `1023 MiB`) |
| `suffix_array_budget(Option<usize>)` (`suffix-array-budget`) | `96 MiB` | any, `None` |
| `index_bits(u32)` (`index-bits`) | `26` | `16`-`30` (32-bit: `26`) |
| `stream_window(Option<usize>)` (`stream-window`) | `2 GiB` | `>= 1 MiB`, `None` |
| `stream_segment_log(u32)` (`stream-segment-log`) | `23` (`8 MiB`) | `16`-`30` (32-bit: `25`) |
| `archive_stream_from(Option<usize>)` (`archive-stream-from`) | `1 GiB` | any, `None` |
| `one_stream_max(Option<usize>)` (`one-stream-max`) | `32 MiB` | any, `None` |
| `self_stream_max(Option<usize>)` (`self-stream-max`) | `8 MiB` | any, `None` |
| `random_parse_max(Option<usize>)` (`random-parse-max`) | `8 MiB` | any, `None` |
| `archive_max_plain(u64)` (`archive-max-plain`) | `2 GiB` | `0`-`4 GiB` |
| `corrections_full_max(Option<usize>)` (`corrections-full-max`) | `8 MiB` | any, `None` |
| `deflate_analysis_max(Option<usize>)` (`deflate-analysis-max`) | `256 MiB` | any, `None` |
| `xz_memory(Option<usize>)` (`xz-memory`) | `1 GiB` | any, `None` |
| `zstd_after_max(Option<usize>)` (`zstd-after-max`) | `8 MiB` | any, `None` |
| `base64_share(Option<usize>)` (`base64-share`) | `32` | `>= 1`, `None` |

Metadata and errors (`Limits::ALL: &'static [Limit]`):

```rust
// Clone, Copy, Debug, PartialEq, Eq
#[non_exhaustive]
pub struct Limit {
    pub name: &'static str,    // name Limits::set takes (kebab-case)
    pub default: &'static str, // default formatted as CLI value (e.g. "256M")
    pub range: (u64, u64),     // inclusive valid range on this target
    pub bytes: bool,           // true if size in bytes, false if plain count
    pub none: bool,            // whether None (no limit) is accepted
    pub about: &'static str,   // one-line description
}

// Clone, Copy, Debug, PartialEq, Eq, Display, core::error::Error
#[non_exhaustive]
pub enum LimitError {
    Unknown,       // no limit has that name
    OutOfRange,    // value outside Limit::range
    NotRemovable,  // None passed where Limit::none is false
}
```

## `DecodeOptions`

`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default` (`DecodeOptions::new()`).

| Method | Default | Description |
| --- | --- | --- |
| `pub const fn new() -> Self` | - | Default settings. |
| `pub const fn max_output(self, bytes: usize) -> Self` | `usize::MAX` | Cap rebuilt output and rebuilt history versions at `bytes` (`Error::TooLarge`). For untrusted deltas, set `max_memory` as well. |
| `pub const fn max_memory(self, bytes: Option<usize>) -> Self` | `None` (no limit beyond the format's own) | Refuse deltas needing more than `bytes` of memory besides the output, what the base's streams expand to and each thread's fixed state (`Error::TooLarge` before allocating): container inner output and rebuilt streams, `xz`/`zstd` compressor tables, copies and transforms of the base by layers (filtered copies, DEX/Java remapped copies, rewritten word-layer bases, call-site tables, base64/font transforms), layer and archive-entry outputs, and rebuilt history versions. Peak heap is at most `bytes + T × W + E + O` (see its rustdoc; `W` = 8 MiB per thread, 64 MiB with level 6 context mixing). |
| `pub const fn threads(self, threads: usize) -> Self` | `0` (adaptive, up to all cores) | Max worker threads (ignored without `std`). |
| `pub const fn stream_ahead(self, bytes: Option<usize>) -> Self` | 64 MiB | Decoded bytes a stream decoder holds ahead of its writing, beyond a segment a thread (at least one segment; `None`: a segment more a thread). More can keep many cores busy at that much more memory. |
| `pub const fn xz_memory(self, bytes: Option<usize>) -> Self` | 1 GiB | RAM budget for parallel threads rebuilding xz streams (at least 1 thread; `None`: any; kept in whole MiB; reaches worker threads); same output on any count. |

## `Encoder` and `Decoder`

Reusable state (`Debug`, `Default`, `Send`, `Sync`) retaining model tables and scratch memory across calls. Because encoding and decoding take `&mut self`, keep one per thread or wrap in a `Mutex`.

| Type | Methods | Notes |
| --- | --- | --- |
| `Encoder` | `fn new() -> Self`<br>`fn encode_into<B: Base + ?Sized>(&mut self, base: &B, new: &[u8], options: Options, out: &mut Vec<u8>) -> Result<(), Error>` | Replaces `out` with delta (reusing `out`'s capacity when large enough); clears on history error. |
| `Decoder` | `fn new() -> Self`<br>`fn decode_into<B: Base + ?Sized>(&mut self, base: &B, delta: &[u8], options: DecodeOptions, out: &mut Vec<u8>) -> Result<(), Error>` | Replaces `out` while reusing capacity; clears on error. |

## `Base`, `Version`, and `Chain`

### `Base` (sealed trait)

Impls: single bases (`[u8]`, `Vec<u8>`, `[u8; N]`; `Encoded = Vec<u8>`), histories (`[Version<'_>]`, `Vec<Version<'_>>`, `[Version<'_>; N]`; `Encoded = Result<Vec<u8>, Error>`), and blanket delegations for `&T`, `&mut T`, and `Box<T>` where `T: Base + ?Sized`.

### `Version<'a>`

`Clone`, `Copy`, `Debug`, `PartialEq`, `Eq`.

```rust
pub enum Version<'a> {
    Data(&'a [u8]),
    Delta(&'a [u8]),
}
```

Passed oldest first; each `Version::Delta` rebuilds from preceding entries.

### `Chain`

Stateful multi-version encoder/decoder (`Clone`, `Debug`, `Send`, `Sync`; mutation takes `&mut self`) retaining earlier versions allowed by `Options::history_window` and `Options::history_bytes` without rebuilding earlier deltas. A reader needs limits at least as large as the encoder's (or `None`), or `read` returns `Error::NeedsEarlier`.

| Method | Signature | Description |
| --- | --- | --- |
| `new` | `fn new(options: Options) -> Self` | Empty history. |
| `after` | `fn after(history: &[Version], options: Options, decode: DecodeOptions) -> Result<Self, Error>` | Continue `history`, rebuilding only the retained versions once. |
| `push` | `fn push(&mut self, new: &[u8]) -> Vec<u8>` | Encode `new` against retained versions and append it. |
| `read` | `fn read(&mut self, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error>` | Decode `delta` against retained versions, append it, and return an owned copy (`Vec<u8>`). |
| `read_ref` | `fn read_ref(&mut self, delta: &[u8], options: DecodeOptions) -> Result<&[u8], Error>` | Like `read`, returning a borrowed slice of the retained version without copying. |
| `len` | `fn len(&self) -> usize` | Number of versions currently retained (latest plus retained earlier versions; `0` when empty). |
| `is_empty` | `fn is_empty(&self) -> bool` | `true` before the first `push` or `read`. |
| `latest` | `fn latest(&self) -> Option<&[u8]>` | Borrow the most recently pushed or read version, if any. |
| `options` | `const fn options(&self) -> Options` | The `Options` this chain encodes with. |

## `Error`

`#[non_exhaustive]`, `Clone`, `Copy`, `Debug`, `PartialEq`, `Eq`, `Display`, `core::error::Error`.

| Variant | Meaning |
| --- | --- |
| `Truncated` | Delta ended early (or wrong `base`). |
| `Corrupt` | Malformed delta or wrong `base`. |
| `TooLarge` | Output exceeds `max_output`, memory a step needs exceeds `max_memory`, or a format limit or the address space is exceeded. |
| `UnsupportedVersion` | Unknown format version byte or non-ndelta data. |
| `MissingFeature(&'static str)` | Decode (or history rebuild) encountered a layer whose [Cargo feature](./cargo-features.md) was omitted at compile time: `"containers"`, `"corrections"`, `"xz"`, `"zstd"`, `"jvm"`, `"fonts"`, `"base64"`, `"words"`, or `"cm"`. |
| `NeedsEarlier(usize)` | Delta requires this count of earlier versions (`history.len()`). |
| `Mismatch` | Integrity check failed (`Options::check`; wrong base or damaged delta). Stream decoders report after writing bytes. |
