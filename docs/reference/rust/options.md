---
title: Options and DecodeOptions
description: Complete reference for ndelta::Options, DecodeOptions, and Limits/Limit/LimitError builders and memory accounting.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust/options
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: draft
  aliases:
    - ndelta options
    - decodeoptions
    - max_memory
    - ndelta limits api
  prev: ./functions.md
  next: ./histories.md
---

# `Options` and `DecodeOptions`

## `Options`

`Options` implements `Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, and `Default` (`Options::new()`, level 3). Every constructor and builder is `const fn` and takes `self` by value:

- `pub const MAX_LEVEL: u8 = 6`
- `pub const fn new() -> Self`: Default options (`Options::level(3)`).
- `pub const fn level(level: u8) -> Self`: Select level `0`..=`6` (values `> 6` clamp to `6`).

### Core, parallelism, and integrity

| Builder method | Default | Description |
| --- | --- | --- |
| `threads(usize)` | `0` (all cores) | Max worker threads (ignored without `std`). Output bytes are identical for any thread count. |
| `check(bool)` | `false` | Append a 4-byte integrity checksum (XXH64 low 32 bits, 5 bytes on the wire including its 1-byte tag) of `new`, verified automatically on decode. |
| `limits(Limits)` | `Limits::new()` | Pass advanced encoder size and memory limits by value (see [`Limits`](#limits-limit-and-limiterror)). |

### Speed and search tuning

| Builder method | Default | Description |
| --- | --- | --- |
| `search_depth(u8)` | `1` | Multiply parser search effort (`1`-`16`, clamped): more index ways, suffix-array candidates, and match depth. Encodes proportionally longer; decode speed is unchanged. |
| `max_slowdown(Option<u16>)` | `-1`..`-3`: `125`, `-4`: `150`, `-5`: `400`, `-6`: `1000` | Cap modelled decode time as a percentage of the fastest candidate (`>= 100`, clamped; `None` removes the cap). Levels 1-3 still weigh decode time against size; for size first, use level 5 or 6 with `None`. Does not limit archive expansion, the font layer, or level 6 binary context mixing. |
| `big_streams(bool)` | `false` | Expand container streams up to 4 GiB plain text / 4 GiB total (default 256 MiB / 1 GiB; 32-bit stays 256 MiB), using more encode and decode RAM. Bypasses `Limits::archive_stream_from`. |

### History bounds

The immediately preceding version is always available; these bounds apply to earlier versions before it.

| Builder method / function | Default | Description |
| --- | --- | --- |
| `history_window(Option<usize>)` | `None` (all given) | Earlier versions considered besides the previous one (`Some(0)`: only the previous one; `None`: all). Also caps `Chain` retention. |
| `history_bytes(Option<usize>)` | `Some(1 << 30)` (1 GiB) | Max total bytes of earlier versions considered besides the previous one, newest first (`Some(0)`: only the previous one; `None`: unlimited). Also caps `Chain` retention. |
| `history_refs(Option<usize>)` | `Some(7)` | Max earlier versions a delta may name besides the previous one (`Some(0)`: none; `None`: unlimited). |
| `ndelta::history_window(options: Options) -> usize` | - | `const fn` returning how many recent versions `encode_with` can inspect (`usize::MAX` by default, or `n + 1` with `history_window(Some(n))`). |

### Layer toggles

Feature toggles permit or suppress optional format layers. Layers whose [Cargo feature](../cargo-features.md) was omitted at compile time are always skipped during encoding.

Switches marked *level* follow the compression level unless set explicitly: setting `true` overrides the level default where the layer is supported (see each row for level floors), and setting `false` disables it at every level.

| Builder method | Default | Cargo feature | Effect |
| --- | --- | --- | --- |
| `containers(bool)` | *level*: from level 2 (executables from 3) | `containers` | Gzip, zip, PNG, and PDF stream expansion (`true` works from level 1; level 0 writes raw operations only). |
| `corrections(bool)` | `true` | `corrections` | Non-zlib deflate rebuild via token corrections. |
| `xz(bool)` | `true` | `xz` | Recognized `.xz` stream expansion (at level 6, or wherever `xz_high(true)`). |
| `xz_high(bool)` | *level*: level 6 | `xz` | Enable slow `.xz` preset rebuilds below level 6, or disable at level 6 when `false` (requires `xz(true)` and containers). |
| `zstd(bool)` | `true` | `zstd` | Pipe-written `zstd` frames (levels 3-4; 16-21 with `zstd_high(true)`) and standalone `zstd_after` frames. |
| `zstd_high(bool)` | *level*: level 6 | `zstd` | Enable pipe-written `zstd` levels 16-21 below level 6, or disable at level 6 when `false` (requires `zstd(true)` and containers). |
| `jvm(bool)` | `true` | `jvm` | Android DEX and Java `.class` table renumbering. |
| `fonts(bool)` | *level*: from level 3 | `fonts` | TrueType `glyf`/`loca` outline field splitting. |
| `codesign(bool)` | *level*: from level 3 | core | Omit Mach-O page hashes and recompute them on decode (at levels 0-2, taken by size alone if enabled). |
| `call_sites(bool)` | *level*: from level 3 | core | Code executable call-site tables against the base's. |
| `zstd_after(bool)` | *level*: level 2 | `zstd` | Code mostly new binary data as one `zstd` frame after the base where clearly smaller (up to `Limits::zstd_after_max`; `true` works from level 1). |
| `base64(bool)` | *level*: from level 2 | `base64` | Decode long base64 runs before diffing (governed by `Limits::base64_share`). |
| `words(bool)` | *level*: from level 5 | `words` | Base-vocabulary text rewriting (`true` enables at levels 1-4; `false` disables at levels 5-6). |
| `cm(bool)` | `true` | `cm` | Level 6 context-mixing literal coder (`false` uses level 5's literal coder). |

## `DecodeOptions`

`DecodeOptions` implements `Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, and `Default` (`DecodeOptions::new()`). All methods are `pub const fn`:

| Method | Default | Description |
| --- | --- | --- |
| `new() -> Self` | - | Default settings (unlimited output and memory, adaptive threads). |
| `max_output(self, bytes: usize) -> Self` | `usize::MAX` | Cap rebuilt output and any rebuilt earlier history versions at `bytes` (`Error::TooLarge`). Always pair with `max_memory` for untrusted deltas. |
| `max_memory(self, bytes: Option<usize>) -> Self` | `None` | Cap extra decode memory before allocating it (`Error::TooLarge`). See [Peak heap accounting](#peak-heap-accounting). |
| `threads(self, threads: usize) -> Self` | `0` (adaptive, up to all cores) | Max worker threads (ignored without `std`). |
| `stream_ahead(self, bytes: Option<usize>) -> Self` | `Some(64 << 20)` (64 MiB) | Decoded bytes a stream decoder buffers ahead of writing beyond one segment per thread (`None`: one extra segment per thread). |
| `xz_memory(self, bytes: Option<usize>) -> Self` | `Some(1 << 30)` (1 GiB) | RAM budget for parallel threads rebuilding `.xz` streams (at least 1 thread; `None`: unlimited; stored in whole MiB; same output on any count). |

### Peak heap accounting

`DecodeOptions::max_memory(Some(bytes))` bounds **extra** allocations made during decoding: container inner outputs and rebuilt streams, `xz`/`zstd` recompression tables, layer copies and transforms of `base` (filtered copies, DEX/Java remapped copies, rewritten word-layer bases, call-site tables, base64/font transforms), archive-entry outputs, and rebuilt history versions.

Total peak heap during decode is bounded by:

```text
peak_heap <= bytes + (T * W) + E + O
```

- `bytes`: the `max_memory` cap
- `T`: active worker threads (`DecodeOptions::threads`, or one per core); up to `2 * threads - 1` when a segmented delta's archive entries decode across all threads beside its other segments
- `W`: fixed per-thread decoder state (**8 MiB** per thread, measured <= 5.6 MiB; **64 MiB** per thread when decoding level 6 context-mixing deltas, measured <= 40 MiB)
- `E`: three times what compressed streams inside your own `base` expand to (a stream abandoned by the scan counts up to its single-stream limit), plus per-byte layer tables of at most **33 bytes per byte of `base`** and **64 bytes per byte of `delta`**
- `O`: the rebuilt output (`max_output`, plus allocator/decoder slack of 64 B, or +2 MiB from 1 MiB upward); for stream decoders, also the in-flight and read-ahead segments (`2 * threads + 1` segments plus `stream_ahead`, or all segments while reading a trailing filter header), any filtered output buffer, and up to 3× the delta length while growing a whole-layer delta buffer

```rust
use ndelta::{DecodeOptions, Error};

let opts = DecodeOptions::new()
    .max_output(10 << 20)
    .max_memory(Some(64 << 20))
    .threads(2);

match ndelta::decode_with(&base, &delta, opts) {
    Ok(new) => { /* verified within bounds */ }
    Err(Error::TooLarge) => { /* rejected before allocating */ }
    Err(e) => return Err(e),
}
```

## `Limits`, `Limit`, and `LimitError`

`Limits` (`Copy`, `Clone`, `Debug`, `PartialEq`, `Eq`, `Default`) exposes 15 encoder bounds. `const` builder methods clamp values into range; `Limits::set(self, name: &str, value: Option<u64>) -> Result<Self, LimitError>` validates runtime values against `Limits::ALL: &'static [Limit]` (taking pre-parsed byte counts or integers, without string suffix parsing).

Sizes are stored in whole KiB (rounded down), `suffix_array_max` in whole MiB; the encoder also rounds `one_stream_max`, `self_stream_max`, and `random_parse_max` down to whole MiB.

```rust
#[non_exhaustive]
pub struct Limit {
    pub name: &'static str,    // kebab-case name accepted by Limits::set
    pub default: &'static str, // default formatted as CLI value (e.g. "256M")
    pub range: (u64, u64),     // inclusive valid range on this target
    pub bytes: bool,           // true for byte sizes, false for counts/logs
    pub none: bool,            // whether None (unbounded) is allowed
    pub about: &'static str,   // one-line description
}

#[non_exhaustive]
pub enum LimitError {
    Unknown,       // unrecognized limit name
    OutOfRange,    // value outside Limit::range
    NotRemovable,  // None passed where Limit::none is false
}
```

See [Limits and how to change them](../limits.md) for the complete 15-limit table, defaults, ranges, and worked CLI/Rust examples.
