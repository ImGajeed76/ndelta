---
title: Cargo features and platforms
description: Cargo feature flags, decoder code-size impact, no_std and wasm32 support, 32-bit limits, and reproducibility guarantees for ndelta.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cargo-features
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - cargo features
    - no_std
    - wasm32
    - ndelta platforms
    - decoder size
  prev: ./limits.md
  next: ./format.md
---

# Cargo features and platforms

Pure Rust (MSRV 1.92, edition 2024); zero third-party/C dependencies. Internal workspace crates: `ndelta-sais` (suffix arrays), `ndelta-memmem` (substring search), `ndelta-sha256`, `ndelta-deflate`, `ndelta-xz`, `ndelta-zstd`.

## Feature flags

All 10 features are enabled by default. Disable any format feature during encoding with `Options::<name>(false)` in Rust or `--no-<name>` on the CLI (see [Layer switches](./cli/encode.md#layer-switches)).

| Feature | Implies | Size | Adds |
| --- | --- | --- | --- |
| `std` | subcrate `std` | ~100 KB | Multi-threading, streaming (`encode_stream` / `decode_stream`), runtime CPU detection |
| `containers` | `ndelta-deflate` | ~386 KB* | Zlib-written gzip, zip, PNG, PDF stream expansion (*with `corrections`, `xz`, `zstd`) |
| `corrections` | `containers` | ~67 KB | Non-zlib deflate rebuild via token corrections |
| `xz` | `containers`, `ndelta-xz` | ~81 KB | Recognized `.xz` streams (rebuilt as liblzma 5.8 writes them) |
| `zstd` | `containers`, `ndelta-zstd` | ~122 KB | Pipe-written zstd tool frames (`3`-`4`, `16`-`21`; libzstd 1.5.6-1.5.7) and `--zstd-after` frames |
| `jvm` | - | ~42 KB | Android DEX and Java `.class` renumbering |
| `fonts` | - | ~43 KB | TrueType `glyf`/`loca` outline field splitting (WOFF2-style) |
| `base64` | - | ~8 KB | Pre-diff decoding of long base64 runs (notebooks, HTML, attachments) |
| `cm` | - | ~17 KB | Level 6 context-mixing literal coder (off: uses level 5's literal coder) |
| `words` | - | ~9 KB | Base-vocabulary text rewriting (default at `-5`-`-6`; `-1`-`-4` with `--words`) |

Core (always compiled): levels 0-6 (except `cm` and `words`) and executable filters.

The repository's research builds are compiler switches, not Cargo features, and not part of the API: `RUSTFLAGS="--cfg ndelta_knobs"` reads `NDT_*` environment switches (it needs `std`), and `--cfg ndelta_research` (with `ndelta_knobs`) adds internal benchmark and diagnostic helpers.

### Decoder binary sizes

Measured by `research/tools/sizecheck/check.sh` on native `x86_64` Linux (`opt-level = 3`, LTO, `strip = true`, `panic = "abort"`, minus an empty binary). Linker dead-code elimination drops unused encoder code automatically (no separate decoder feature flag).

![Chart of compiled decoder binary size in MB: Core no_std 0.42 MB, Core + std 0.52 MB, All format features wasm32 0.87 MB (0.37 MB gz), Defaults native 1.08 MB](../assets/charts/decoder-size-light.png){ .light-only }
![Chart of compiled decoder binary size in MB: Core no_std 0.42 MB, Core + std 0.52 MB, All format features wasm32 0.87 MB (0.37 MB gz), Defaults native 1.08 MB](../assets/charts/decoder-size-dark.png){ .dark-only }

For reference, the `wasm32` all-features decoder compresses to **0.37 MB** gzipped, and a native defaults build including both encoder and decoder is **2.11 MB**. Missing decoder features return `Error::MissingFeature("<name>")` on deltas using that layer. Trimming recipes and `Cargo.toml` examples: [Build a smaller decoder](../how-to/trim-binary-size.md).

## Platforms and reproducibility

- **Targets:** 64-bit, 32-bit (`i686`), `wasm32`, bare-metal `no_std` + `alloc` (tested: `x86_64-unknown-none`).
- **`no_std` and `wasm32`:** Disable `std` (including `wasm32-unknown-unknown`); requires `alloc`, single-threaded, in-memory only.
- **32-bit limits:** Address-space caps (~1.3 GB level 1, ~0.9 GB level 3, ~0.2 GB level 5); larger inputs return `Error::TooLarge` (no truncation). `index-bits` caps at `26` and `stream-segment-log` at `25`, and expanded streams stay at 256 MiB even with `--big-streams` ([Limits](./limits.md)).
- **Reproducibility:** Same inputs, level, and options yield byte-identical deltas across architectures, `std`/`no_std`, and `--threads`/`Options::threads` counts (fixed 8-job segment layout on large inputs).
