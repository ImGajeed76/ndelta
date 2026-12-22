---
title: Decode untrusted deltas safely
description: Protect ndelta decoders against oversized outputs, wrong bases, damaged patches, and slow recompression layers.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/untrusted-deltas
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: draft
  aliases:
    - untrusted deltas
    - max-output
    - delta security
    - integrity check
  prev: ./choose-a-level.md
  next: ./batch-decode.md
---

# Decode untrusted deltas safely

A few bytes of delta can describe gigabytes of output, or of data the decoder expands and compresses again. Cap output size and memory, verify integrity, and bound CPU time. Examples below use `handbook-v1.md`, `handbook-v2.md`, and `v2.nd` from [Quickstart](../quickstart.md).

## 1. Cap output size and memory

By default, both output size and the decoder's memory are unlimited. For untrusted deltas, set **both**:

- `--max-output` / `DecodeOptions::max_output`: refuses deltas whose rebuilt output exceeds the limit before decoding (`Error::TooLarge`, exit `1`).
- `--max-memory` / `DecodeOptions::max_memory`: refuses deltas that need more than this much **extra memory** (expanded archives, `xz`/`zstd` recompression tables, rewritten base copies, and rebuilt history versions) before allocating it (`Error::TooLarge`, exit `1`). Total process memory can still be higher—budget the limit plus:
  - **8 MiB per thread** (or **64 MiB per thread** when decoding `-6` context-mixing deltas),
  - **the rebuilt output** (`--max-output`), and
  - **about 3× what archives inside your `BASE` expand to** (plus small per-byte tables).
  See [`DecodeOptions::max_memory`](../reference/rust-api.md#decodeoptions) for the exact accounting.

=== "CLI"
    ```bash
    ndelta decode --max-output 200 --max-memory 4M handbook-v1.md v2.nd -o rebuilt-small.md
    ```

    !!! output
        ```text
        error: 'v2.nd' rebuilds 414 B, exceeding --max-output 200 B
        ```

    Suffixes `K`, `M`, `G`, `T` mean KiB, MiB, GiB, TiB (e.g. `10M`).

=== "Rust"
    ```rust
    use ndelta::{DecodeOptions, Error};

    let opts = DecodeOptions::new()
        .max_output(10 << 20)
        .max_memory(Some(64 << 20));
    match ndelta::decode_with(&base, &delta, opts) {
        Ok(new) => { /* use new */ }
        Err(Error::TooLarge) => { /* reject oversized delta */ }
        Err(e) => return Err(e),
    }
    ```

## 2. Verify authenticity and integrity

Against hostile senders, verify a cryptographic signature with a **trusted key**, or compare the delta's (or rebuilt file's) SHA-256 against an **expected digest obtained from a trusted channel**—never a digest supplied alongside the patch by the same untrusted sender.

When you control encoding and want to catch accidental corruption or a wrong base, add `--check` or `Options::default().check(true)`. This adds a 4-byte non-cryptographic checksum (XXH64's low 32 bits, 5 bytes on the wire including its 1-byte wrapper tag), verified automatically on decode (`Error::Mismatch` on failure):

```bash
ndelta encode --check handbook-v1.md handbook-v2.md -o v2-checked.nd
ndelta decode handbook-v2.md v2-checked.nd -o bad.md
```

!!! output
    ```text
    wrote v2-checked.nd: 21 B (5.1% of 414 B) in 0.6 ms
    error: 'v2-checked.nd' failed integrity check (wrong base or corrupt delta); no
           output file was written
    ```

With `-o`, `ndelta` normally writes a temporary file beside the target and renames it only on success, leaving the target untouched on failure. If the target directory denies creating temporary files and an allowed overwrite (`-f`, or `y` at the prompt) targets an existing writable file that is not an input, the CLI falls back to writing in place—so for untrusted inputs, always decode to a fresh path in a writable staging directory and move it into place only after exit `0`. On stdout, unverified bytes stream before the check finishes; discard them if `ndelta` exits `1`.

## 3. Bound CPU time

!!! warning
    `--max-output` and `--max-memory` bound bytes, not CPU time. Deltas that expand archives make the decoder recompress `xz` or high-level `zstd` at a few MB/s, which can busy a worker for minutes at large limits.

- Keep `--max-output` and `--max-memory` as small as possible.
- Limit parallelism with `--threads 1` or `DecodeOptions::new().threads(1)`. `ndelta` has no built-in timeout; run untrusted decodes in a subprocess with an external timeout if you need hard cancellation.
- In Rust, omit the `containers`, `xz`, and `zstd` features unless you need archive expansion ([Build a smaller decoder](./trim-binary-size.md)).
