---
title: Delta format
description: Overview of the frozen ndelta format version 1, its stability promise, and its wire specification and conformance rules.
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
  status: published
  aliases:
    - delta format
    - wire format
    - format spec
    - conformance
  prev: ./cargo-features.md
  next: ../bindings/c/index.md
---

# Delta format

!!! info "Format version 1 is frozen"
    Every delta the version 1 decoder accepts on the day of the freeze, every later `ndelta` decoder implementing the same layers accepts and decodes to the same output. See [Stability promise](#stability-promise).

Authoritative wire specification: [`research/FORMAT.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/FORMAT.md). Static trained tables live in [`research/format-data`](https://github.com/ImGajeed76/ndelta/tree/main/research/format-data) in the repository.

## Structure

There is no separate magic header: the first byte identifies the delta kind (low-bit tags for core deltas and short history references; exact tag bytes for other layers):

- **Core and raw deltas:** bit-packed splices (`xxxxxxx1`), varint-header coded deltas (`xxxxxx10`, tANS or range-coded), and raw level-0 operations (`0x50`, `0x60`).
- **Wrapper layers:** history (`xxxxx100`, `0x08`), executable/table filters (`0x20`), compressed containers including deflate, `xz`, and `zstd` (`0x40`), base64 (`0x70`), TrueType fonts (`0x80`), standalone zstd frames (`0x90`), base-vocabulary words (`0xA0`), and trailing integrity checks (`0xB0`).

Unknown or retired tags are refused; the Rust crate reports them as `Error::UnsupportedVersion`.

## Conformance

Every core layout, level 0, executable/table filter (except filter 5 below), history, base64, font, word, and check layer is mandatory for a conforming decoder and fully specified in [`research/FORMAT.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/FORMAT.md) and `research/format-data`.

The **archive/container (`0x40` and filter 5), `xz`, and `zstd` layers are optional for conformance**. Because they rebuild compressed streams byte for byte as specific encoders write them, their exact output is defined by `ndelta`'s three reference crates in `crates/` rather than re-specified step by step in prose:

| Layer | Feature name(s) | Reference crate |
| --- | --- | --- |
| Deflate / gzip / zip / PNG / PDF (`0x40` and filter 5; `containers` = zlib recipes, `corrections` = non-zlib deflate) | `containers`, `corrections` | `ndelta-deflate` |
| `xz` streams (inside `0x40` containers) | `xz` | `ndelta-xz` |
| `zstd` frames (inside `0x40` or `0x90`) | `zstd` | `ndelta-zstd` |

A conforming decoder may omit any of these layers and must then refuse deltas requiring them as a missing feature naming the feature above (`Error::MissingFeature("<name>")` in Rust).

## Stability promise

Every byte string the version 1 decoder accepts on the day of the freeze, every later decoder implementing those layers accepts and decodes to the same output. "Accepted" means the forms [`research/FORMAT.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/FORMAT.md) allows: its canonical forms and the forms it lists as non-canonical by design.

A later decoder:

- refuses no delta the version 1 decoder accepts (for the layers it implements);
- accepts nothing differently: every accepted delta decodes to the same output;
- may fix crashes, hangs and other bugs (a delta that crashed the decoder was never accepted);
- may give a refused delta a different error kind (`Error::Corrupt`, `Error::Truncated` and the others are library API and can change in a normal release).

The format grows only through values the specification keeps for later versions, which version 1 refuses. A stored corpus of frozen deltas (`crates/ndelta/tests/data/frozen`) checks the promise on every build. See "Compatibility" in [`research/FORMAT.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/FORMAT.md).
