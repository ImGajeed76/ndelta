---
title: Choose a compression level
description: Pick the right ndelta compression level (-0 to -6) and archive flags (--xz-high, --zstd-high) for your workload.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/choose-a-level
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: beginner
  time_estimate: 4m
  status: draft
  aliases:
    - compression levels
    - ndelta levels
    - xz-high
    - zstd-high
  prev: ../tutorial/histories.md
  next: ./untrusted-deltas.md
---

# Choose a compression level

Pass `-0`–`-6` (`--level N`) to `ndelta encode`, or `Options::level(n)` in Rust. A default decoder handles every level without knowing which was used.

## Levels

| Level | Use when | Trade-off |
| --- | --- | --- |
| `-0` | Decode speed first (caches, IPC). | Raw copies and literals; largest delta. |
| `-1` | Fast encode and decode. | Fastest compressed level. |
| `-2` | Text, fast decode. | `-3` matching, fast coding; leaves archives unexpanded. |
| `-3` | Default. | Balanced; expands gzip, zip, and zstd levels 3–4 (other zstd levels stay compressed). |
| `-4` | Smaller than `-3`. | Faster encode than `-5`; faster font and image decode than `-5`. |
| `-5` | Small patches (downloads, releases). | Slower encode; adds base vocabulary and ARM64 branch rewriting. |
| `-6` | Minimum size. | Slower decode (text context mixing); also expands xz and zstd levels 16–21. |

## Compare levels on your files

Test candidate levels on your files (and time `ndelta decode` when decode speed matters). Example on a gzipped archive:

```bash
ndelta encode -2 handbook-v1.tar.gz handbook-v2.tar.gz -o v2-l2.nd
ndelta encode -3 handbook-v1.tar.gz handbook-v2.tar.gz -o v2-l3.nd
ndelta encode -5 handbook-v1.tar.gz handbook-v2.tar.gz -o v2-l5.nd
ndelta encode -6 handbook-v1.tar.gz handbook-v2.tar.gz -o v2-l6.nd
```

!!! output
    ```text
    wrote v2-l2.nd: 1,644 -> 1,620 bytes (98.5% of new) in 2.5 ms
    wrote v2-l3.nd: 1,644 -> 222 bytes (13.5% of new) in 2.7 ms
    wrote v2-l5.nd: 1,644 -> 199 bytes (12.1% of new) in 8.6 ms
    wrote v2-l6.nd: 1,644 -> 197 bytes (12.0% of new) in 18 ms
    ```

Container expansion turns on at `-3`.

## Slow archive expansion below `-6`

Use `--xz-high` (effective at `-4` and `-5`) or `--zstd-high` (effective below `-6`) to expand xz or zstd levels 16–21 without `-6`'s text context-mixing cost:

```bash
ndelta encode -5 --xz-high handbook-v1.tar.xz handbook-v2.tar.xz -o v2.nd
ndelta encode -5 --zstd-high pkg-v1.tar.zst pkg-v2.tar.zst -o v2.nd
```

!!! warning
    Decoders recompress expanded xz and high-level zstd byte for byte (often a few MB/s). Use `--xz-high`, `--zstd-high`, or `-6` only when bandwidth savings outweigh decode CPU.

In Rust: `Options::level(5).xz_high(true)` or `.zstd_high(true)`. For decoders compiled without optional Cargo features (`--no-*`), see [CLI reference](../reference/cli.md#layer-switches).
