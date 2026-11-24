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

=== "Source code"
    | Level | Delta size | Decode time |
    | --- | --- | --- |
    | -0 | 1.62 | 0.72 |
    | -1 | 1.17 | 0.94 |
    | -2 | 1.01 | 0.96 |
    | -3 | 1.00 | 1.00 |
    | -4 | 0.96 | 1.27 |
    | -5 | 0.94 | 1.90 |
    | -6 | 0.90 | 3.93 |

    { .chart type=bar title="Source code relative to -3 (1.0 = default; lower is better)" }

=== "Executables"
    | Level | Delta size | Decode time |
    | --- | --- | --- |
    | -0 | 2.59 | 0.15 |
    | -1 | 1.39 | 0.26 |
    | -2 | 1.22 | 0.31 |
    | -3 | 1.00 | 1.00 |
    | -4 | 0.94 | 1.02 |
    | -5 | 0.92 | 1.37 |
    | -6 | 0.92 | 2.31 |

    { .chart type=bar title="Executables relative to -3 (1.0 = default; lower is better)" }

Medians across 209 source-code pairs (`-3`: 1.68 KiB, 0.67 ms) and 33 executable pairs (`-3`: 550 KiB, 54.4 ms), normalized to `-3` (single-threaded CLI); see [Benchmarks](../explanation/benchmarks.md).

| Lvl | Use when | What changes |
| --- | --- | --- |
| `-0` | Decode speed first (caches, IPC). | Raw copies and literals; largest delta. |
| `-1` | Fast encode and decode. | Fastest compressed level. |
| `-2` | Fast text decode. | `-3` matching, fast coding; expands archives only when fast enough to pay. |
| `-3` | Default. | Balanced; expands gzip, zip, PNG/PDF, and default zstd (`3`–`4`). |
| `-4` | Smaller than `-3`, faster than `-5`. | Deeper matching with `-3` literal coding. |
| `-5` | Small releases and downloads. | Slower encode; adds text and ARM64 rewriting. |
| `-6` | Minimum size. | Text context mixing (slower decode); expands xz and high zstd (`16`–`21`). |

## Compare levels on your files

Test candidate levels on your own files. Example on a gzipped archive:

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

Here `-2` skips expansion to protect decode speed, while `-3` expands the archive.

## Slow archive expansion

Both `--xz-high` and `--zstd-high` work from `-2` (`-2`–`-5`, since `-0` and `-1` leave archives compressed) without `-6`'s text context-mixing cost; pass `--no-xz-high` or `--no-zstd-high` at `-6` for the reverse:

```bash
ndelta encode -5 --xz-high handbook-v1.tar.xz handbook-v2.tar.xz -o v2.nd
ndelta encode -5 --zstd-high pkg-v1.tar.zst pkg-v2.tar.zst -o v2.nd
```

!!! warning
    Decoders recompress expanded xz and high-level zstd byte for byte (often a few MB/s). Use `--xz-high`, `--zstd-high`, or `-6` only when bandwidth savings outweigh decode CPU.

In Rust: `Options::level(5).xz_high(true)` / `.zstd_high(true)` (or `false` at level 6). For decode-time caps (`--max-slowdown`) and limits, see [Limits](../reference/limits.md); for minimal decoders, see [CLI reference](../reference/cli.md#layer-switches).
