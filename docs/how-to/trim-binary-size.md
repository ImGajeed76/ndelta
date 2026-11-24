---
title: Build a smaller decoder
description: Trim ndelta's compiled decoder size for embedded, Wasm, or updater binaries by disabling unused Cargo features and matching encoder flags.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/trim-binary-size
  type: how-to
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: draft
  aliases:
    - trim binary size
    - smaller decoder
    - wasm decoder size
    - missing feature
  prev: ./stream-large-files.md
  next: ./script-with-ndelta.md
---

# Build a smaller decoder

Disable unused Cargo features to shrink the native stripped LTO `ndelta` decoder from ~1.01 MB to ~0.52 MB (`std`) or ~0.42 MB (`no_std` + `alloc`; `wasm32` defaults start at 0.87 MB / 0.37 MB gzipped). Linker dead-code elimination drops unused encoder code automatically.

## 1. Disable features in `Cargo.toml`

Set `default-features = false` and enable only the layers you decode. Executable filters are always part of the core, so plain files and executables need no optional format features:

```toml
[dependencies]
ndelta = { git = "https://github.com/ImGajeed76/ndelta", default-features = false, features = ["std"] }
```

For `wasm32-unknown-unknown` or `no_std` (`alloc` is always required; single-threaded, in-memory only):

```toml
[dependencies]
ndelta = { git = "https://github.com/ImGajeed76/ndelta", default-features = false }
```

See [Cargo features and platforms](../reference/cargo-features.md) for each feature's size and dependency chain.

## 2. Disable matching layers in the encoder

Cargo feature names map 1:1 to encoder flags. Disable every feature you omitted from the decoder, or decoding returns `Error::MissingFeature("<name>")`. These seven flags cover all optional layers across every level (disabling `containers` disables `corrections` and `xz`; `--no-zstd` also disables standalone `zstd` frames at `-2` or with `--zstd-after`):

=== "CLI"
    ```bash
    ndelta encode --no-containers --no-zstd --no-jvm --no-fonts --no-base64 --no-words --no-cm \
      handbook-v1.tar.gz handbook-v2.tar.gz -o handbook-nocont.nd
    ```

    !!! output
        ```text
        wrote handbook-nocont.nd: 1,644 -> 1,599 bytes (97.3% of new) in 1.5 ms
        ```

=== "Rust"
    ```rust
    use ndelta::Options;

    let opts = Options::level(3)
        .containers(false)
        .zstd(false)
        .jvm(false)
        .fonts(false)
        .base64(false)
        .words(false)
        .cm(false);
    // Single-base `encode_with` returns `Vec<u8>` directly.
    let delta: Vec<u8> = ndelta::encode_with(&base, &new, opts);
    ```

Notice the trade-off on `.tar.gz`: without `containers`, compressed archives diff as raw bytes (1,599 B vs 222 B). If you patch compressed archives, keep `containers` or diff uncompressed payloads.

## 3. Verify with `ndelta info`

Pass the base file (used to compute rebuilt size) and delta to check required features before shipping—or add `--json` in CI to assert the `features` array matches your decoder build. Against a default encode (`ndelta encode handbook-v1.tar.gz handbook-v2.tar.gz -o handbook-tar-l3.nd`):

```bash
ndelta info handbook-v1.tar.gz handbook-tar-l3.nd
```

!!! output
    ```text
    delta     222 bytes
    rebuilds  1,644 bytes
    check     none
    coded as  archives and compressed streams, expanded
    needs     the base alone; the optional parts containers (cargo features)
    ```

With `containers` disabled:

```bash
ndelta info handbook-v1.tar.gz handbook-nocont.nd
```

!!! output
    ```text
    delta     1,599 bytes
    rebuilds  1,644 bytes
    check     none
    coded as  copies and literals, in separate streams
    needs     the base alone; no optional parts
    ```
