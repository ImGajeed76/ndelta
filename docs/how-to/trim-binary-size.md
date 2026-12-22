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

Disable unused Cargo features to shrink the native stripped LTO `ndelta` decoder from ~1.08 MB to ~0.52 MB (`std`) or ~0.42 MB (`no_std` + `alloc`; `wasm32` defaults start at 0.87 MB / 0.37 MB gzipped). Linker dead-code elimination drops unused encoder code automatically.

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
    Using the `log-v1.gz` / `log-v2.gz` pair from [Choose a compression level](./choose-a-level.md#compare-levels-on-your-files):

    ```bash
    ndelta encode --no-containers --no-zstd --no-jvm --no-fonts --no-base64 --no-words --no-cm \
      log-v1.gz log-v2.gz -o log-nocont.nd
    ```

    !!! output
        ```text
        wrote log-nocont.nd: 179 B (29.9% of 599 B) in 0.7 ms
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

Notice the trade-off on `.gz`: without `containers`, compressed streams diff as raw bytes (179 B vs 35 B). If you patch compressed archives, keep `containers` or diff uncompressed payloads.

## 3. Inspect headers and test with your trimmed build

`ndelta info` reads outer delta headers without decoding—useful as a quick pre-flight check (or with `--json` in CI), though it does not inspect nested layers inside font, call-site, base64, or container deltas and does not verify the base or integrity check unless `--decode` is passed. Encode a default delta and inspect both:

```bash
ndelta encode log-v1.gz log-v2.gz -o log-l3.nd
ndelta info log-v1.gz log-l3.nd
```

!!! output
    ```text
    delta     35 B
    rebuilds  599 B
    check     none
    format    containers (expanded archives/streams)
    requires  base file; features: containers
    ```

With `containers` disabled:

```bash
ndelta info log-v1.gz log-nocont.nd
```

!!! output
    ```text
    delta     179 B
    rebuilds  599 B
    check     none
    format    copies and literals
    requires  base file only
    ```

To guarantee a patch decodes cleanly—including nested layers and integrity checks—test it with your actual trimmed decoder build (or run `ndelta info --decode` with the real base when verifying with the full CLI).
