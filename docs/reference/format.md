---
title: Delta format
description: Overview and pointer to the draft ndelta format version 2 wire specification and conformance rules.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/format
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: advanced
  time_estimate: 2m
  status: draft
  aliases:
    - delta format
    - wire format
    - format spec
    - conformance
  prev: ./cargo-features.md
---

# Delta format

!!! warning "Draft format — not yet frozen"
    `ndelta` format version 2 is a draft and may change before freeze. Format v1 is retired; decoders do not need to support it.

Authoritative wire specification: [`research/FORMAT.md`](../../research/FORMAT.md). Static trained tables live in `research/format-data` in the repository.

## Structure

There is no separate magic header: the first byte identifies the delta kind (low-bit tags for core deltas and short history references; exact tag bytes for other layers):

- **Core and raw deltas:** bit-packed splices (`xxxxxxx1`), varint-header coded deltas (`xxxxxx10`, tANS or range-coded), and raw level-0 operations (`0x50`, `0x60`).
- **Wrapper layers:** history (`xxxxx100`, `0x08`), executable/table filters (`0x20`), compressed containers including deflate and `xz` (`0x40`), base64 (`0x70`), TrueType fonts (`0x80`), standalone zstd frames (`0x90`), base-vocabulary words (`0xA0`), and trailing integrity checks (`0xB0`).

Unknown or retired tags must be refused as an unsupported version (`Error::UnsupportedVersion` in the Rust crate).

## Conformance

Every core layout, level 0, filter, history, base64, font, word, and check layer is mandatory for a conforming decoder and fully specified in [`research/FORMAT.md`](../../research/FORMAT.md) and `research/format-data`.

The **archive/container, `xz`, and `zstd` layers are optional for conformance**. Because they rebuild compressed streams byte for byte as specific encoders write them, their exact output is defined by `ndelta`'s three reference crates in `crates/` rather than re-specified step by step in prose:

| Layer | Feature name(s) | Reference crate |
| --- | --- | --- |
| Deflate / gzip / zip / PNG / PDF (`containers` = zlib recipes, `corrections` = non-zlib deflate) | `containers`, `corrections` | `ndelta-deflate` |
| `xz` streams (inside `0x40` containers) | `xz` | `ndelta-xz` |
| `zstd` frames (inside `0x40` or `0x90`) | `zstd` | `ndelta-zstd` |

A conforming decoder may omit any of these layers and must then refuse deltas requiring them as a missing feature naming the feature above (`Error::MissingFeature("<name>")` in Rust).
