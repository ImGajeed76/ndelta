---
title: ndelta decode
description: Complete flag reference for ndelta decode, covering resource caps for untrusted deltas, histories, batch mode, and in-place safety.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli/decode
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - ndelta decode
    - decode flags
    - max-output
    - max-memory
  prev: ./encode.md
  next: ./info.md
---

# `ndelta decode`

Rebuild `NEW` from `BASE` (or an `EARLIER...` version history) and `DELTA`, or batch-decode multiple items from a manifest.

```text
ndelta decode [options] BASE DELTA [-o NEW]
ndelta decode [options] EARLIER... DELTA [-o NEW]
ndelta decode [options] --list FILE
```

## Input and output

| Option | Default | Description |
| --- | --- | --- |
| `-o PATH` | stdout | Write rebuilt output atomically to `PATH` (default when stdout is non-TTY; `-` forces stdout even on a TTY). |
| `-f`, `--force` | off | Overwrite existing output without prompting. Required to overwrite non-interactively and with `--list`. |
| `-d DELTA` | - | Pass an earlier history version as a delta rebuilt from preceding entries. Repeatable. |
| `--list FILE` | - | Batch-decode from a TSV, JSONL, or JSON array manifest (`FILE` or `-`), writing each item's `NEW`. Incompatible with positional paths, `-d`, and `-o`. See [Batch manifests](./batch-manifests.md). |

## Resource caps (untrusted deltas)

Always set both `--max-output` and `--max-memory` (and an external subprocess timeout) when decoding deltas from untrusted sources. See [Decode untrusted deltas safely](../../how-to/untrusted-deltas.md).

| Option | Default | Description |
| --- | --- | --- |
| `--max-output SIZE` | unlimited | Refuse deltas rebuilding more than `SIZE` bytes (per item with `--list`) before allocating output, exiting `1`. Also caps any rebuilt earlier history versions. |
| `--max-memory SIZE` | unlimited | Cap extra decode memory (per item with `--list`) before allocating it: expanded containers, `xz`/`zstd` recompression tables, layer-rewritten base copies, and rebuilt history versions. Exits `1` if exceeded. |

!!! note "Extra memory vs total process RSS"
    `--max-memory` bounds **extra** decoder allocations. Total process memory is roughly this limit plus the rebuilt output (`--max-output`), `BASE` (and about 3× what archives inside `BASE` expand to, plus per-byte layer tables), and fixed per-thread state (8 MiB per thread, or 64 MiB per thread when decoding `-6` context-mixing deltas). See [`DecodeOptions::max_memory`](../rust/options.md#peak-heap-accounting) for the exact peak-heap formula.

## Threads, logging, and help

| Option | Default | Description |
| --- | --- | --- |
| `--threads N` | adaptive | Max worker threads (`0` = adaptive, up to all cores). In `--list` mode, sets concurrent manifest workers (default: all cores). |
| `--json` | off | Print one JSON summary object to stdout (including errors); requires `-o PATH` pointing to a file except with `--list`. See [JSON schemas](./json-and-env.md#json-output). |
| `-q` | off | Suppress stderr summary, progress bar, and notes (overrides `-v` for summary; `-vv` still logs debug traces). |
| `-v`, `-vv` | off | `-v`: print summary even when stderr is not a terminal. `-vv`: also print debug trace lines. |
| `--color WHEN` | `auto` | Control stderr ANSI color: `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print `decode` help and exit `0`. |

## Behavioral details

- **In-place decode (`NEW == BASE`):** Passing `-f` with `-o` pointing to the same file as `BASE` (including via a symlink or in `--list`) is safe when temp files can be created in the target directory: `ndelta` writes to a temporary file, closes inputs, and atomically renames over `BASE`.
- **Integrity checks:** If `DELTA` was created with `--check`, `ndelta decode` verifies the 4-byte checksum automatically. On mismatch, it removes the temporary file, leaves any existing target untouched, and exits `1`.
- **Lazy history rebuilds:** When decoding a history containing `-d DELTA` entries, `ndelta` only rebuilds earlier versions actually referenced by the final `DELTA` and drops them once no later step needs them.
- **Missing features:** If `DELTA` uses an optional layer compiled out of the binary, `decode` exits `1` naming the missing [Cargo feature](../cargo-features.md).
