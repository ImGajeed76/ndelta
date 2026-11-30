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

A few bytes of delta can describe gigabytes of output, or of data the decoder expands and compresses again. Cap output size and memory, verify integrity, and bound CPU time.

## 1. Cap output size and memory

By default, both output size and the decoder's memory are unlimited. For untrusted deltas, set **both**:

- `--max-output` / `DecodeOptions::max_output`: refuses deltas whose rebuilt output exceeds the limit before decoding (`Error::TooLarge`, exit `1`).
- `--max-memory` / `DecodeOptions::max_memory`: refuses deltas that need more memory than the limit besides the output, what the streams in your `BASE` expand to and each thread's fixed tables—expanded containers, the `xz` / `zstd` tables to compress them again (up to hundreds of MiB at their high levels), copies of `BASE` that layers make (the words layer's dictionary of it, as it is made), history versions, the streams of a base a layer made rather than your `BASE` untouched, such as a history version, a filtered or rewritten copy of `BASE`, or base64's or a font's expanded one (`Error::TooLarge`, exit `1`, before allocating). A decode then peaks at most at the limit plus 8 MiB a thread (64 MiB a thread decoding level 6's context mixing), what `BASE`'s streams expand to (three times; a stream the scan gives up on up to its limit, 256 MiB), small tables (at most 33 bytes a byte of `BASE` and 64 a byte of the delta), and the output.

=== "CLI"
    ```bash
    ndelta decode --max-output 200 --max-memory 4M handbook-v1.md v2.nd -o rebuilt.md
    ```

    !!! output
        ```text
        error: 'v2.nd' rebuilds 414 bytes, more than --max-output 200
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

Against hostile senders, verify a cryptographic signature or SHA-256 hash of the delta (before decoding) or rebuilt file (after decoding) yourself.

When you control encoding and want to catch accidental corruption or a wrong base, add `--check` or `Options::default().check(true)`. Decoders verify the 5-byte check automatically (`Error::Mismatch` on failure):

```bash
ndelta encode --check handbook-v1.md handbook-v2.md -o v2-checked.nd
ndelta decode handbook-v2.md v2-checked.nd -o bad.md
```

!!! output
    ```text
    wrote v2-checked.nd: 414 -> 21 bytes (5.1% of new) in 0.8 ms
    error: 'v2-checked.nd' rebuilt data that fails its check: it was made from
           another base, or is damaged; nothing was written
    ```

With `-o`, a failed check leaves the target untouched. On stdout, unverified bytes stream before the check finishes; discard them if `ndelta` exits `1`.

## 3. Bound CPU time

!!! warning
    `--max-output` and `--max-memory` bound bytes, not CPU time. Deltas that expand archives make the decoder recompress `xz` or high-level `zstd` at a few MB/s, which can busy a worker for minutes at large limits. A crafted DEX file in `BASE` whose classes share overlapping class data makes the DEX remap walk the same bytes once per class: time that grows with the square of the file's size.

- Keep `--max-output` and `--max-memory` as small as possible.
- Limit parallelism with `--threads 1` or `DecodeOptions::new().threads(1)`. `ndelta` has no built-in timeout; run untrusted decodes in a subprocess with an external timeout if you need hard cancellation.
- In Rust, omit the `containers`, `xz`, and `zstd` features unless you need archive expansion ([Build a smaller decoder](./trim-binary-size.md)).
