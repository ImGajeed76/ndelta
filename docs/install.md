---
title: Install ndelta
description: Install the ndelta CLI from Git with Cargo or add the ndelta crate to a Rust project.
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
  status: draft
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
        ```text
        ndelta 0.1.0 (<commit> <date>)
        ```

    Builds from a source archive without Git metadata print `ndelta 0.1.0`.

    For a smaller binary, see [Build a static release binary](./how-to/build-dist-binary.md). For completions and the man page, see [CLI reference](./reference/cli.md#completions-and-man-page).

=== "Rust library"
    Add to `Cargo.toml`:

    ```toml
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
