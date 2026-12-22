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
  status: draft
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

| Feature | Implies | Default | Encoder disable (`Options` / CLI) | Adds | Size vs defaults |
| --- | --- | --- | --- | --- | --- |
| `std` | subcrate `std` | yes | — | Multi-threading, streaming (`encode_stream`/`decode_stream`/`decode_stream_mut`), runtime CPU detection | ~100 KB |
| `containers` | `ndelta-deflate` | yes | `containers(false)` / `--no-containers` | Zlib-written gzip, zip, PNG, PDF stream expansion | ~386 KB (with `corrections`, `xz`, `zstd`) |
| `corrections` | `containers` | yes | `corrections(false)` / `--no-corrections` | Non-zlib deflate rebuild via token corrections | ~67 KB |
| `xz` | `containers`, `ndelta-xz` | yes | `xz(false)` / `--no-xz` | Recognized xz streams (rebuilt as liblzma 5.8 writes them) | ~81 KB |
| `zstd` | `containers`, `ndelta-zstd` | yes | `zstd(false)` / `--no-zstd` | Pipe-written zstd tool frames (levels 3–4, 16–21; libzstd 1.5.6–1.5.7, e.g. `makepkg` / `tar --zstd`) and standalone `--zstd-after` frames | ~122 KB |
| `jvm` | — | yes | `jvm(false)` / `--no-jvm` | DEX (Android) and Java class renumbering | ~42 KB |
| `fonts` | — | yes | `fonts(false)` / `--no-fonts` | TrueType `glyf`/`loca` outline field splitting (WOFF2-style) | ~43 KB |
| `base64` | — | yes | `base64(false)` / `--no-base64` | Pre-diff decoding of long base64 runs (notebooks, HTML, attachments) | ~8 KB |
| `cm` | — | yes | `cm(false)` / `--no-cm` | Level 6 context-mixing literal coder (off: level 6 uses level 5's literal coder) | ~17 KB |
| `words` | — | yes | `words(false)` / `--no-words` | Base-vocabulary text rewriting (default at levels 5–6; levels 1–4 with `--words` / `Options::words(true)`) | ~9 KB |

Core (always compiled): levels 0–6 (except `cm` and `words`) and executable filters.

The repository's research builds are compiler switches, not Cargo features, and not part of the API: `RUSTFLAGS="--cfg ndelta_knobs"` reads `NDT_*` environment switches (it needs `std`), and `--cfg ndelta_research` (with `ndelta_knobs`) adds internal benchmark and diagnostic helpers.

### Decoder binary sizes

Measured by `research/tools/sizecheck/check.sh` on native `x86_64` Linux (`opt-level = 3`, LTO, `strip = true`, `panic = "abort"`, minus an empty binary). Linker dead-code elimination drops unused encoder code automatically (no separate decoder feature flag).

| Configuration | Decoder (MB) |
| --- | --- |
| Core (`no_std` + `alloc`, native) | 0.42 |
| Core + `std` (native) | 0.52 |
| All format features (`wasm32`, `no_std`) | 0.87 |
| Defaults (native) | 1.08 |

{ .chart type=bar horizontal legend=false title="Compiled decoder size in MB (lower is better)" }

Full build sizes (`wasm32` gzipped: 0.37 MB; native defaults encoder + decoder: 2.11 MB):

| Configuration | Decoder | Encoder + decoder |
| --- | --- | --- |
| Core (`no_std` + `alloc`, native) | 0.42 MB | — |
| Core + `std` (native) | 0.52 MB | — |
| Defaults (native) | 1.08 MB | 2.11 MB |
| All format features (`wasm32`, `no_std`) | 0.87 MB (0.37 MB gzipped) | — |

Missing decoder features return `Error::MissingFeature("<name>")` on deltas using that layer. Trimming recipes and `Cargo.toml` examples: [Build a smaller decoder](../how-to/trim-binary-size.md).

## Platforms and reproducibility

- **Targets:** 64-bit, 32-bit (`i686`), `wasm32`, bare-metal `no_std` + `alloc` (tested: `x86_64-unknown-none`).
- **`no_std` and `wasm32`:** Disable `std` (including `wasm32-unknown-unknown`); requires `alloc`, single-threaded, in-memory only.
- **32-bit limits:** Address-space caps (~1.3 GB level 1, ~0.9 GB level 3, ~0.2 GB level 5); larger inputs return `Error::TooLarge` (no truncation). `index-bits` caps at `26` and `stream-segment-log` at `25`, and expanded streams stay at 256 MiB even with `--big-streams` ([Limits](./limits.md)).
- **Reproducibility:** Same inputs, level, and options yield byte-identical deltas across architectures, `std`/`no_std`, and `--threads`/`Options::threads` counts (fixed 8-job segment layout on large inputs).
