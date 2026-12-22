---
title: Known issues and limits
description: Current stability status, decode-time trade-offs, memory and platform limits, and safety caveats of ndelta.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/explanation/known-issues
  type: explanation
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: draft
  aliases:
    - known issues
    - platform limits
    - stability
    - format freeze
  prev: ./benchmarks.md
  next: ../reference/cli.md
---

# Known issues and limits

`ndelta` is `0.1.0` and has the following current limits.

## Format and release stability

Format version 1 is frozen: every delta the version 1 decoder accepts, every later decoder implementing those layers accepts and decodes to the same output (crashes and other bugs aside; error kinds may change in a release). Deltas from builds before the freeze may not decode on later releases; archiving them requires keeping the matching decoder build. Installation is git-only (not crates.io). The CLI and Rust library APIs are also `0.1.0` pre-release; fuzz targets, stored golden encoder deltas, and the frozen decoder corpus guard round-trip correctness. See [Delta format](../reference/format.md).

## `zstd` and `xz` framing limits

- **`zstd` expansion** targets frames written from a pipe (omitting a content size in the frame header, as `makepkg`, `tar --zstd`, and `zstd < file` do) at levels `3`–`4` or `16`–`21` (with `--zstd-high` / `-6`). Standalone file commands like `zstd file.tar` embed a content size and are not expanded.
- **`xz` expansion** targets streams whose preset, integrity check, and block size `ndelta` can identify and reproduce byte for byte via `ndelta-xz`.

To check whether a top-level container layer was used, run `ndelta info BASE DELTA` and look for `containers` in `format` (its absence does not rule out nested container layers).

## Slow decodes on `xz` and high-level `zstd`

Level 6 (unless `--no-xz-high` / `--no-zstd-high`)—and levels 2–5 with `--xz-high` or `--zstd-high`—expands recognized `.xz` streams and pipe-written `zstd` CLI level 16–21 frames, recompressing changed streams byte-for-byte on decode (roughly `xz -6e` speed for `.xz`, 1–6 MB/s for high-level zstd). Smaller deltas trade off against minutes of CPU work at gigabyte scale. `--max-slowdown` does not limit archive expansion.

`--max-output` (`DecodeOptions::max_output`) and `--max-memory` (`DecodeOptions::max_memory`) cap output size and memory, not wall-clock time. Because `--no-xz` and `--no-zstd` are encoder-side flags, services decoding untrusted deltas must pair output and memory caps with a subprocess timeout—or compile the Rust decoder without the `xz` and `zstd` Cargo features so such deltas fail immediately with `Error::MissingFeature`. See [Decode untrusted deltas safely](../how-to/untrusted-deltas.md).

## Wrong base without `--check`

Integrity checks (`--check` / `Options::check(true)`) append a 4-byte checksum (XXH64's low 32 bits, 5 bytes on the wire including its 1-byte wrapper tag) of the rebuilt output—not of the base up front—and default to off so tiny patches stay minimal. Most wrong-base decodes fail with `Error::Corrupt` or `Error::Truncated`, but single-region splice deltas can succeed and emit silent wrong bytes unless verified by `--check` or an external hash of the rebuilt file.

`decode_stream` verifies the check only after writing all bytes, returning `Error::Mismatch` at the end; callers must stage and discard streamed output on error (the CLI handles this via a temp file).

## Interrupt-safe, not crash-safe

`-o PATH` normally writes a temp file beside the target and atomically renames it on completion; failed or interrupted runs (`Ctrl+C`, `SIGTERM`) leave no partial output and preserve existing files. If the target directory denies creating temp files and an allowed overwrite (`-f`, or `y` at the prompt) targets an existing writable file that is not an input, the CLI falls back to writing that file in place (in which case a failure mid-write can truncate it). The CLI has no `--fsync` flag and omits `fsync` on the file and parent directory, so immediate power loss or a kernel crash after exit can lose the renamed file. Callers requiring power-loss durability must `fsync` the output file and parent directory themselves.

## Memory and platform limits

- **64-bit targets:** In-memory `encode`/`decode` hold `base`, `new`, and encoder index structures in RAM. For multi-gigabyte files, `--stream` / `encode_stream` streams `NEW` in 8 MiB segments and indexes bases over 2 GiB one 2 GiB window at a time while memory-mapping `BASE`. Encoder memory and time caps are tunable defaults; see [Limits and how to change them](../reference/limits.md).
- **Multi-version histories:** By default, history encoding and `Chain` hold the latest version plus up to 1 GiB of earlier versions in RAM; set `--history-window` or `--history-bytes` (`Options::history_window`, `Options::history_bytes`) to bound memory on long chains.
- **32-bit targets (`i686`, `wasm32`):** Inputs and encoder memory must fit in the 32-bit address space (~1.3 GB level 1, 0.9 GB level 3, 0.2 GB level 5); oversized inputs fail with `Error::TooLarge` rather than truncating. `index-bits` caps at `26` and `stream-segment-log` at `25`, and expanded streams stay at 256 MiB.
- **`no_std`:** `encode_stream`, `decode_stream`, and `decode_stream_mut` require `std`; `no_std` and `wasm32-unknown-unknown` decode in memory, single-threaded.

## Streaming and CLI input limits

- `--stream` (`encode_stream`) requires a single `BASE` (not a multi-version history) and a regular `NEW` file with a known byte length (not stdin `-`). Above two segments (16 MiB by default) it skips whole-file executable filters and container layers (though changed zip entries up to `archive-max-plain` still expand), so executable and non-zip archive deltas can be larger than in-memory ones.
- `BASE` is always a file path on the CLI, never stdin (`-`).
- Early stdout close (`ndelta decode ... | head`) exits `0` by design, affecting `set -o pipefail` scripts.
