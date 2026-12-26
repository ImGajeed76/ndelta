---
title: Install ndelta
description: Install the ndelta CLI from crates.io, add the Rust crate, or build the C and C++ library.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/install
  type: how-to
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.94
  language: en
  difficulty: beginner
  time_estimate: 3m
  status: stable
  aliases:
    - install ndelta
    - cargo install ndelta
    - add ndelta crate
  prev: ./index.md
  next: ./quickstart.md
---

# Install ndelta

## Prebuilt binaries

Every [release](https://github.com/ImGajeed76/ndelta/releases/latest) has the CLI (`ndelta-*`) and the C/C++ library (`libndelta-*`) for Linux (x86-64, ARM64), macOS (ARM64), and Windows (x86-64). They need no Rust toolchain. `SHA256SUMS.txt` lists the checksum of each archive.

## Build with Cargo

Requires Rust 1.94+ (`rustc --version`).

=== "CLI"
    ```bash
    cargo install ndelta-cli
    ```

    Verify:

    ```bash
    ndelta --version
    ```

    !!! output
        ![Terminal output of ndelta --version showing ndelta 0.1.0 with commit hash and date](./assets/terminal/install-version-light.png){ .light-only }
        ![Terminal output of ndelta --version showing ndelta 0.1.0 with commit hash and date](./assets/terminal/install-version-dark.png){ .dark-only }

    Builds installed from crates.io (or a source archive without Git metadata) print `ndelta 0.1.0`; builds from a Git checkout append the short commit hash and date.

    For a smaller binary, see [Build a static release binary](./how-to/build-dist-binary.md). For completions and the man page, see [CLI reference](./reference/cli.md#completions-and-man-page).

=== "Rust"
    Add to `Cargo.toml`:

    ```toml title="Cargo.toml"
    [dependencies]
    ndelta = "0.1"
    ```

    Or:

    ```bash
    cargo add ndelta
    ```

    Verify:

    ```bash
    cargo check
    ```

    See [Embed ndelta in Rust](./tutorial/rust-library.md) and [Cargo features](./reference/cargo-features.md).

=== "C / C++"
    Build the shared and static libraries (`libndelta`) from `bindings/c/`:

    ```bash
    git clone https://github.com/ImGajeed76/ndelta
    cd ndelta/bindings/c
    cargo build --release
    ```

    Headers are in `bindings/c/include/` (`ndelta.h` for C11 and `ndelta.hpp` for C++17). See [C and C++ bindings](./bindings/c/index.md) for linking, `pkg-config`, and examples.
