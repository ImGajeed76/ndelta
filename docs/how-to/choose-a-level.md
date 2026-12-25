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
  status: published
  aliases:
    - compression levels
    - ndelta levels
    - xz-high
    - zstd-high
  prev: ../tutorial/histories.md
  next: ./untrusted-deltas.md
---

# Choose a compression level

Pass `-0` to `-6` (`--level N`) to `ndelta encode`, or `Options::level(n)` in Rust. A default decoder handles every level without knowing which was used.

## Levels

=== "Source code"
    ![Chart of source code delta size and decode time by compression level (-0 to -6) relative to -3](../assets/charts/levels-source-light.png){ .light-only }
    ![Chart of source code delta size and decode time by compression level (-0 to -6) relative to -3](../assets/charts/levels-source-dark.png){ .dark-only }

=== "Executables"
    ![Chart of executable delta size and decode time by compression level (-0 to -6) relative to -3](../assets/charts/levels-exec-light.png){ .light-only }
    ![Chart of executable delta size and decode time by compression level (-0 to -6) relative to -3](../assets/charts/levels-exec-dark.png){ .dark-only }

Totals from the single-threaded CLI benchmark (`b58a7246`) across 320 held-out source-code pairs (`-3`: 14.8 KB average patch, 1.6 ms apply) and 60 held-out Linux x64 executable pairs (`-3`: 2.41 MB average patch, 265 ms apply), normalized to `-3`; see [Benchmarks](../explanation/benchmarks.md).

| Lvl | Source (size / dec) | Execs (size / dec) | Use when & what changes |
| --- | --- | --- | --- |
| `-0` | `1.90×` / `0.47×` | `2.55×` / `0.13×` | Decode speed first (caches, IPC). Raw copies and literals; largest delta. |
| `-1` | `1.35×` / `0.77×` | `1.23×` / `0.24×` | Fast encode and decode. Fastest compressed level; leaves archives compressed. |
| `-2` | `1.04×` / `0.78×` | `1.14×` / `0.26×` | Faster decode than `-3` (~4× faster on executables, ~1.14× larger); expands archives only when fast enough to pay. |
| `-3` | `1.00×` / `1.00×` | `1.00×` / `1.00×` | **Default.** Balanced; expands gzip, zip, PNG/PDF, and pipe-written default zstd (`3`-`4`). |
| `-4` | `0.88×` / `1.53×` | `0.98×` / `1.27×` | Smaller than `-3`, faster than `-5`. Deeper matching with `-3` literal coding. |
| `-5` | `0.86×` / `3.23×` | `0.96×` / `1.64×` | Small releases and downloads. Slower encode; adds text and ARM64 rewriting. |
| `-6` | `0.83×` / `7.09×` | `0.95×` / `4.44×` | Minimum size. Text context mixing (slower decode); expands recognized xz and pipe-written high zstd (`16`-`21`). |

## Compare levels on your files

Test candidate levels on a gzipped log where one early line changes:

```bash
FMT='record-%04g: service=api region=eu-west retries=3 timeout_ms=250'
seq -f "$FMT" 1 200 | gzip -n > log-v1.gz
seq -f "$FMT" 1 200 \
  | sed '5s/timeout_ms=250/timeout_ms=500/' \
  | gzip -n > log-v2.gz

ndelta encode -1 log-v1.gz log-v2.gz -o v2-l1.nd
ndelta encode -2 log-v1.gz log-v2.gz -o v2-l2.nd
ndelta encode -3 log-v1.gz log-v2.gz -o v2-l3.nd
ndelta encode -5 log-v1.gz log-v2.gz -o v2-l5.nd
ndelta encode -6 log-v1.gz log-v2.gz -o v2-l6.nd
```

!!! output
    ![Terminal output comparing ndelta encode -1 (216 B), -2 (185 B), -3 (35 B), -5 (35 B), and -6 (34 B) on log-v1.gz and log-v2.gz](../assets/terminal/levels-compare-light.png){ .light-only }
    ![Terminal output comparing ndelta encode -1 (216 B), -2 (185 B), -3 (35 B), -5 (35 B), and -6 (34 B) on log-v1.gz and log-v2.gz](../assets/terminal/levels-compare-dark.png){ .dark-only }

Here `-1` leaves the archive compressed and `-2` skips expansion to protect decode speed, while `-3` and up expand the gzip stream.

## Slow archive expansion

Both `--xz-high` and `--zstd-high` are accepted from `-2` through `-5` (since `-0` and `-1` leave archives compressed) without `-6`'s text context-mixing cost; pass `--no-xz-high` or `--no-zstd-high` at `-6` for the reverse. Note that `-2` still weighs decode time against size, so use `-3` or higher to keep expanded high-level `zstd` frames reliably (substitute your own archive paths):

```bash
ndelta encode -5 --xz-high release-v1.tar.xz release-v2.tar.xz -o v2-xz.nd
ndelta encode -5 --zstd-high pkg-v1.tar.zst pkg-v2.tar.zst -o v2-zstd.nd
```

`zstd` expansion targets frames written from a pipe (such as `makepkg`, `tar --zstd`, or `zstd < file`, which omit a content size in the frame header) rather than `zstd file.tar`. `xz` expansion targets streams whose preset, check, and block size `ndelta` can identify (small single-block streams from multithreaded `xz` defaults may not match; `xz -T1` or multi-megabyte tarballs do). Run `ndelta info` and look for `containers` in `format` to confirm a top-level container layer was used (its absence does not rule out expansion inside a nested layer).

!!! warning
    Decoders recompress expanded xz and high-level zstd byte for byte (often a few MB/s), and `--max-slowdown` does not limit archive expansion. Use `--xz-high`, `--zstd-high`, or `-6` only when bandwidth savings outweigh decode CPU.

In Rust: `Options::level(5).xz_high(true)` / `.zstd_high(true)` (or `false` at level 6). For decode-time caps (`--max-slowdown`) and limits, see [Limits](../reference/limits.md); for minimal decoders, see [Layer switches](../reference/cli/encode.md#layer-switches).
