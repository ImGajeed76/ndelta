---
title: ndelta
description: Delta compression in pure Rust for text, binaries, and compressed archives, with a CLI and library.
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
  status: draft
  aliases:
    - ndelta
    - delta compression
    - binary diff rust
    - patch generator
  next: ./install.md
---

# ndelta

`ndelta` produces small patches that rebuild a file from an older base. Built for text; also handles binaries and expands compressed archives.

=== "CLI"
    ```bash
    ndelta encode handbook-v1.md handbook-v2.md -o v2.nd
    ndelta decode handbook-v1.md v2.nd -o rebuilt.md
    ```

    !!! output
        ```text
        wrote v2.nd: 414 -> 16 bytes (3.9% of new) in 0.7 ms
        wrote rebuilt.md: 414 bytes from a 16-byte delta in 0.1 ms
        ```

=== "Rust"
    ```rust
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;
    let delta = ndelta::encode(&base, &new);
    assert_eq!(ndelta::decode(&base, &delta)?, new);
    ```

## Features

- **Pure Rust, zero external dependencies.** Runs on 64-bit, 32-bit, `wasm32`, and `no_std` (with `alloc`).
- **Seven [compression levels](./how-to/choose-a-level.md).** Decoders do not need to know the level.
- **[Multi-version histories](./tutorial/histories.md).** A delta can copy from up to 16 earlier versions.
- **Reproducible output.** Same inputs and options produce the same bytes across platforms and thread counts.

## Where to start

!!! cards { cols=2 }
    - [Install ndelta](./install.md){ icon=download }
      Build the CLI or add the crate.

    - [Quickstart](./quickstart.md){ icon=rocket }
      Encode, inspect, and decode your first delta.

    - [Embed ndelta in Rust](./tutorial/rust-library.md){ icon=code }
      Encode, decode, and handle errors in Rust.

    - [Benchmarks](./explanation/benchmarks.md){ icon=bar-chart-2 }
      Size and speed against zstd, xdelta3, bsdiff, and gdelta.
