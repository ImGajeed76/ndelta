---
title: ndelta
description: Delta compression in pure Rust for text, binaries, and compressed archives, with a CLI, Rust crate, and C/C++ bindings.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/overview
  type: explanation
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: beginner
  time_estimate: 2m
  status: published
  aliases:
    - ndelta
    - delta compression
    - binary diff rust
    - patch generator
  next: ./install.md
---

# ndelta

![ndelta](./assets/brand/ndelta-banner-light.svg){ .light-only }
![ndelta](./assets/brand/ndelta-banner-dark.svg){ .dark-only }

`ndelta` produces small patches that rebuild a file from an older base. Built for text; also handles binaries and expands compressed archives.

=== "CLI"
    ![Terminal running ndelta encode handbook-v1.md handbook-v2.md -o v2.nd (wrote v2.nd: 16 B, 3.9% of 414 B) followed by ndelta decode handbook-v1.md v2.nd -o rebuilt.md (wrote rebuilt.md: 414 B from 16 B delta)](./assets/terminal/index-cli-light.png){ .light-only }
    ![Terminal running ndelta encode handbook-v1.md handbook-v2.md -o v2.nd (wrote v2.nd: 16 B, 3.9% of 414 B) followed by ndelta decode handbook-v1.md v2.nd -o rebuilt.md (wrote rebuilt.md: 414 B from 16 B delta)](./assets/terminal/index-cli-dark.png){ .dark-only }

=== "Rust"
    ```rust
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;
    let delta = ndelta::encode(&base, &new);
    assert_eq!(ndelta::decode(&base, &delta)?, new);
    ```

=== "C++"
    ```cpp
    auto opts = ndelta::Options::level(3).check(true);
    auto delta = ndelta::encode(base, newer, opts);
    auto rebuilt = ndelta::decode(base, delta);
    ```

## Features

- **Pure Rust, zero external dependencies.** Runs on 64-bit, 32-bit, `wasm32`, and `no_std` (with `alloc`).
- **Seven [compression levels](./how-to/choose-a-level.md).** Decoders do not need to know the level.
- **[Multi-version histories](./tutorial/histories.md).** A delta can copy from any earlier version given.
- **Reproducible output.** Same inputs and options produce the same bytes across platforms and thread counts.
- **C11 ABI and C++17 wrapper.** Build `libndelta` for C, C++, or any C FFI language in [C and C++ bindings](./bindings/c/index.md).

## Where to start

New to `ndelta`? Start with the [Quickstart](./quickstart.md) to encode and verify your first delta in five minutes, or jump straight to what you need:

!!! cards { cols=2 }
    - [Quickstart](./quickstart.md){ icon=rocket }
      Encode, inspect, and decode your first delta.

    - [Install ndelta](./install.md){ icon=download }
      Build the CLI, add the Rust crate, or build `libndelta` for C/C++.

    - [Embed ndelta in Rust](./tutorial/rust-library.md){ icon=code }
      Encode, decode, and handle errors in Rust.

    - [Benchmarks](./explanation/benchmarks.md){ icon=bar-chart-2 }
      Size and speed against zstd, hdiffz, xdelta3, brotli, bsdiff, and zucchini.
