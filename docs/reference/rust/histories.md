---
title: Histories and Chain
description: Reference for ndelta's Base trait, Version enum, and stateful Chain encoder/decoder for multi-version delta histories.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/rust/histories
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - ndelta base trait
    - ndelta version
    - ndelta chain
    - chain read_ref
  prev: ./options.md
  next: ./errors-and-info.md
---

# Histories and `Chain`

Multi-version histories let a delta copy from any earlier version in a sequence (for example reverting a deleted section or encoding a two-parent merge). See the [Delta-compress a version history](../../tutorial/histories.md) tutorial for a full walkthrough.

## `Base` (sealed trait)

`encode`, `encode_with`, `decode`, `decode_with`, `Encoder::encode_into`, and `Decoder::decode_into` are generic over `B: Base + ?Sized`. The trait is sealed and implemented for:

| Type `B` | `B::Encoded` | Meaning |
| --- | --- | --- |
| `[u8]`, `Vec<u8>`, `[u8; N]` | `Vec<u8>` | Single base version (encoding is infallible). |
| `[Version<'_>]`, `Vec<Version<'_>>`, `[Version<'_>; N]` | `Result<Vec<u8>, Error>` | Multi-version history (may return `Error` if an earlier `Version::Delta` fails to rebuild). |
| `&T`, `&mut T`, `Box<T>` where `T: Base + ?Sized` | `T::Encoded` | Blanket forwarding impls. |

## `Version`

`Version<'a>` derives `Clone`, `Copy`, `Debug`, `PartialEq`, and `Eq`.

```rust
pub enum Version<'a> {
    Data(&'a [u8]),
    Delta(&'a [u8]),
}
```

- Pass slices **oldest first**: `[v1, v2, v3]`.
- Each `Version::Delta` rebuilds from the preceding entries in the slice. The first entry (`history[0]`) is normally `Version::Data`; a `Version::Delta` works at index `0` only if it was encoded against an empty base (such as the first delta returned by `Chain::push`).
- During decoding, `ndelta` rebuilds only the earlier versions actually referenced by the final delta and drops them once no later step needs them.

## `Chain`

`Chain` is a stateful multi-version encoder and decoder (`Clone`, `Debug`, `Send`, `Sync`; mutation requires `&mut self`). It retains earlier versions allowed by `Options::history_window` and `Options::history_bytes` in memory so subsequent `push` or `read` calls never rebuild earlier deltas.

### Methods

| Method | Signature | Description |
| --- | --- | --- |
| `new` | `fn new(options: Options) -> Self` | Create an empty chain configured with `options`. |
| `after` | `fn after(history: &[Version], options: Options, decode: DecodeOptions) -> Result<Self, Error>` | Initialize a chain from an existing `history`, rebuilding only the retained versions once. |
| `push` | `fn push(&mut self, new: &[u8]) -> Vec<u8>` | Encode `new` against retained versions, append `new` to the chain, and return the delta. |
| `read` | `fn read(&mut self, delta: &[u8], options: DecodeOptions) -> Result<Vec<u8>, Error>` | Decode `delta` against retained versions, append the rebuilt version, and return an owned `Vec<u8>` copy. |
| `read_ref` | `fn read_ref(&mut self, delta: &[u8], options: DecodeOptions) -> Result<&[u8], Error>` | Like `read`, borrowing the newly retained version directly without cloning it. |
| `len` | `fn len(&self) -> usize` | Number of versions currently retained (`0` when empty). |
| `is_empty` | `fn is_empty(&self) -> bool` | `true` before the first `push` or `read`. |
| `latest` | `fn latest(&self) -> Option<&[u8]>` | Borrow the most recently pushed or read version, if any. |
| `options` | `const fn options(&self) -> Options` | Return the `Options` this chain encodes with. |

### Retention and reader compatibility

A `Chain` reading deltas must be configured with `history_window` and `history_bytes` at least as large as the encoder's (or `None` for unbounded), otherwise `read` / `read_ref` returns `Error::NeedsEarlier(n)` when a delta references a version that was already evicted.

```rust
use ndelta::{Chain, DecodeOptions, Options};

let opts = Options::level(3).history_window(Some(8));
let mut writer = Chain::new(opts);
let d1 = writer.push(b"version 1");
let d2 = writer.push(b"version 2");

let mut reader = Chain::new(opts);
let dec = DecodeOptions::new().max_output(1 << 20).max_memory(Some(16 << 20));
assert_eq!(reader.read_ref(&d1, dec)?, b"version 1");
assert_eq!(reader.read_ref(&d2, dec)?, b"version 2");
assert_eq!(reader.len(), 2);
```
