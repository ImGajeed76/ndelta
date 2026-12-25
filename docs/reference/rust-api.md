---
title: Rust API reference
description: Overview of the ndelta Rust crate, API chooser guide, and index of functions, options, streaming, histories, and error types.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust-api
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - rust api
    - ndelta crate
    - rust reference
  prev: ./cli/json-and-env.md
  next: ./rust/functions.md
---

# Rust API reference

All public items are exported at the crate root (`ndelta::*`). `ndelta` is pure Rust (MSRV **1.92**, edition **2024**, zero external dependencies) and supports `no_std` with `alloc` everywhere except the streaming APIs marked **`std`**.

## Reference pages

!!! cards { cols=2 }
    - [Functions, Encoder/Decoder, and streaming](./rust/functions.md){ icon=code }
      One-shot `encode`/`decode`, in-place `_mut` variants, reusable `Encoder`/`Decoder`, and `std` streaming.

    - [`Options` and `DecodeOptions`](./rust/options.md){ icon=sliders }
      Compression levels, speed/history tuning, layer switches, untrusted decode caps, and `Limits` types.

    - [Histories and `Chain`](./rust/histories.md){ icon=git-branch }
      The sealed `Base` trait, `Version<'a>`, and stateful multi-version `Chain` encoding/decoding.

    - [`Error`, `Info`, and inspection](./rust/errors-and-info.md){ icon=alert-circle }
      Header-only `inspect`, `inspect_delta`, `decoded_len`, `Info`, and every `Error` variant.

    - [Limits and how to change them](./limits.md){ icon=gauge }
      All 15 encoder limits, defaults, ranges, and when to raise or lower them.

    - [Cargo features and platforms](./cargo-features.md){ icon=package }
      Feature flags, decoder binary sizes, `no_std` / `wasm32`, 32-bit caps, and reproducibility.

## Which API should I use?

| Use case | API | Page |
| --- | --- | --- |
| Simple in-memory encode or decode | `ndelta::encode`, `ndelta::decode` | [Functions](./rust/functions.md#one-shot-encoding-and-decoding) |
| Custom level, `--check`, or untrusted caps | `ndelta::encode_with`, `ndelta::decode_with` | [Functions](./rust/functions.md#one-shot-encoding-and-decoding) |
| Avoid copying huge binaries during filter passes | `ndelta::encode_with_mut`, `ndelta::decode_stream_mut` | [Functions](./rust/functions.md#one-shot-encoding-and-decoding) / [Streaming](./rust/functions.md#streaming-std-feature) |
| High-throughput loop over many small files | `Encoder::encode_into`, `Decoder::decode_into` | [Functions](./rust/functions.md#encoder-and-decoder) |
| Multi-gigabyte files with bounded RAM (`std`) | `ndelta::encode_stream`, `ndelta::decode_stream` | [Functions](./rust/functions.md#streaming-std-feature) |
| Encode or decode a slice of older versions | `&[Version]` passed to `encode` / `decode` | [Histories](./rust/histories.md#version) |
| Append-only timeline without rebuilding old deltas | `Chain::new`, `Chain::after`, `Chain::push`, `Chain::read_ref` | [Histories](./rust/histories.md#chain) |
| Inspect delta headers without decoding | `ndelta::inspect`, `ndelta::inspect_delta`, `ndelta::decoded_len` | [Errors & Info](./rust/errors-and-info.md#header-inspection) |

## Symbol index

| Item | Kind | Location |
| --- | --- | --- |
| `encode`, `encode_with`, `encode_with_mut`, `decode`, `decode_with` | Functions | [Functions](./rust/functions.md#one-shot-encoding-and-decoding) |
| `Encoder`, `Decoder` | Structs | [Functions](./rust/functions.md#encoder-and-decoder) |
| `encode_stream`, `decode_stream`, `decode_stream_mut` | Functions (`std`) | [Functions](./rust/functions.md#streaming-std-feature) |
| `Options`, `Options::MAX_LEVEL`, `history_window` | Struct, const, fn | [Options](./rust/options.md#options) |
| `DecodeOptions` | Struct | [Options](./rust/options.md#decodeoptions) |
| `Limits`, `Limit`, `LimitError` | Structs, enum | [Options](./rust/options.md#limits-limit-and-limiterror) & [Limits](./limits.md) |
| `Base`, `Version`, `Chain` | Trait, enum, struct | [Histories](./rust/histories.md) |
| `inspect`, `inspect_delta`, `decoded_len`, `Info` | Functions, struct | [Errors & Info](./rust/errors-and-info.md#header-inspection) |
| `Error` | Enum | [Errors & Info](./rust/errors-and-info.md#error) |
