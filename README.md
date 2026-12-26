<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/docs/assets/brand/ndelta-banner-dark.svg">
    <img src="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/docs/assets/brand/ndelta-banner-light.svg" alt="ndelta" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/ImGajeed76/ndelta/actions/workflows/ci.yml"><img src="https://github.com/ImGajeed76/ndelta/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT"></a>
  <a href="https://crates.io/crates/ndelta"><img src="https://img.shields.io/crates/v/ndelta.svg" alt="crates.io"></a>
  <a href="https://docolin.com/imgajeed/ndelta"><img src="https://img.shields.io/badge/docs-docolin-6d4aff.svg" alt="Documentation"></a>
</p>

Delta compression built for text, usable for anything. Pure Rust, zero external dependencies, with a CLI, Rust crate, and C/C++ bindings.

**[Quickstart](https://docolin.com/imgajeed/ndelta/quickstart)** gets you from install to your first verified delta in a few minutes. Everything else (tutorials, how-to guides, architecture, CLI, Rust, and C/C++ references, and limits) lives in the **[documentation](https://docolin.com/imgajeed/ndelta)**.

> **Written by AI.** All of ndelta, the code, the benchmarks and this README, was written by AI
> (Claude 5.5/5.6, GPT 6.3 Astra, and Gemini 4 Neon), with a person directing the work. Everything
> was checked and tested carefully: every result here is measured on held-out files never used
> while tuning, every decoded file is compared with the original, and the format is fuzzed and
> pinned by stored deltas. Still, things can be wrong, so take it with a grain of salt, as you
> would any repository. That is not special to AI: people make mistakes too. Having seen how much
> testing and checking went into this, I think it holds up very well.
>
> -- Oliver

## What it does

- **Pure Rust, zero dependencies.** No third-party crates and no C code. Suffix arrays, substring search, SHA-256, deflate, xz, and zstd are all workspace crates.
- **Runs everywhere Rust does.** 64-bit, 32-bit, `wasm32`, and `no_std` (with `alloc`). Every target and thread count writes byte-identical deltas.
- **Seven compression levels (`-0` to `-6`).** From uncompressed raw copies near `memcpy` speed up to context-mixing deltas; decoders never need to know the level.
- **Multi-version histories.** Deltas can copy from any earlier version in a history for reverts, restores, and merges.
- **Format-aware layers.** Losslessly expands gzip, zip, PNG, PDF, recognized `.xz`, and pipe-written `zstd` streams, and normalizes x86-64, ARM64, DEX/Java `.class`, TrueType fonts, and base64.
- **Frozen wire format (version 1).** Every delta the version 1 decoder accepts, every later decoder implementing those layers decodes to the same bytes.
- **C11 ABI and C++17 wrapper.** Build `libndelta` (`ndelta.h` / `ndelta.hpp`) from [`bindings/c`](bindings/c) for C, C++, or any language with C FFI.

## Install

Download a prebuilt CLI or `libndelta` for Linux (x86-64, ARM64), macOS (ARM64), or Windows (x86-64) from the [latest release](https://github.com/ImGajeed76/ndelta/releases/latest).

Or install the CLI with Cargo (Rust 1.94+):

```bash
cargo install ndelta-cli
```

Or add the library crate in `Cargo.toml`:

```toml
[dependencies]
ndelta = "0.1"
```

Or build the C/C++ shared and static library (`libndelta`) from [`bindings/c`](bindings/c):

```bash
cd bindings/c && cargo build --release
```

## Quick start

```bash
ndelta encode old.txt new.txt -o patch.nd
ndelta info old.txt patch.nd
ndelta decode old.txt patch.nd -o rebuilt.txt
```

In Rust:

```rust
let base = std::fs::read("old.txt")?;
let new = std::fs::read("new.txt")?;
let delta = ndelta::encode(&base, &new);
assert_eq!(ndelta::decode(&base, &delta)?, new);
```

See [Quickstart](https://docolin.com/imgajeed/ndelta/quickstart), [CLI reference](https://docolin.com/imgajeed/ndelta/reference/cli), [Rust API reference](https://docolin.com/imgajeed/ndelta/reference/rust-api), and [C and C++ bindings](https://docolin.com/imgajeed/ndelta/bindings/c).

## Results

Measured on `b58a7246` across **1,256 held-out file pairs** (10 file types) and **50 multi-version histories** (~1.1 million measurements) against `zstd`, `hdiffz`, `xdelta3`, `brotli`, `bsdiff`, and `zucchini`. `ndelta` produces the smallest patches across all 10 file types (14-23% smaller on text and binaries, up to 4-5x smaller on ZIP/deb/tar archives), trading encode/decode CPU for smaller deltas at higher levels.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/docs/assets/charts/overview-dark.svg">
  <img alt="Patch size against time to make and apply patches across all 10 file types" src="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/docs/assets/charts/overview-light.svg">
</picture>

Full per-type charts, tables, methodology, limits, and raw data live in [Benchmarks and comparisons](https://docolin.com/imgajeed/ndelta/explanation/benchmarks) and the standalone reproducible benchmark repository [ndelta-bench](https://github.com/ImGajeed76/ndelta-bench).

## Contributing

Bug reports, files that compress badly, and pull requests are welcome. See [CONTRIBUTING.md](https://github.com/ImGajeed76/ndelta/blob/main/.github/CONTRIBUTING.md). Report security problems [privately](https://github.com/ImGajeed76/ndelta/security/advisories/new).

## License

MIT. See [LICENSE](LICENSE).
