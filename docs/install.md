---
title: Install ndelta
description: Install the ndelta CLI from Git, add the Rust crate, or build the C and C++ library.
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
    - rust >= 1.92
  language: en
  difficulty: beginner
  time_estimate: 3m
  status: published
  aliases:
    - install ndelta
    - cargo install ndelta
    - add ndelta crate
  prev: ./index.md
  next: ./quickstart.md
---

# Install ndelta

Requires Rust 1.92+ (`rustc --version`). Source install from Git only (not on crates.io yet).

=== "CLI"
    ```bash
    cargo install --git https://github.com/ImGajeed76/ndelta ndelta-cli
    ```

    Verify:

    ```bash
    ndelta --version
    ```

    !!! output
        ![Terminal output of ndelta --version showing ndelta 0.1.0 with commit hash and date](./assets/terminal/install-version-light.png){ .light-only }
        ![Terminal output of ndelta --version showing ndelta 0.1.0 with commit hash and date](./assets/terminal/install-version-dark.png){ .dark-only }

    The short commit hash and date vary per Git checkout; builds from a source archive without Git metadata print `ndelta 0.1.0`.

    For a smaller binary, see [Build a static release binary](./how-to/build-dist-binary.md). For completions and the man page, see [CLI reference](./reference/cli.md#completions-and-man-page).

=== "Rust"
    Add to `Cargo.toml`:

    ```toml title="Cargo.toml"
    [dependencies]
    ndelta = { git = "https://github.com/ImGajeed76/ndelta" }
    ```

    Or:

    ```bash
    cargo add --git https://github.com/ImGajeed76/ndelta ndelta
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
