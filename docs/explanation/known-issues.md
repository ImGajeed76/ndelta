---
title: Known issues and limits
description: Real caveats and current limitations in ndelta 0.1.0, including zstd/xz framing limits, slow archive decodes, unchecked splice behavior, and streaming trade-offs.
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
  time_estimate: 3m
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

`ndelta` is currently `0.1.0` pre-release: installation is git-only (not on crates.io yet), and CLI flags or Rust library APIs may still change between minor versions (the version 1 wire format itself is frozen; see [Delta format](../reference/format.md)).

Below are the practical caveats that are easiest to run into.

## `zstd` and `xz` framing limits

- **`zstd` expansion** only targets frames written from a pipe (omitting a content size in the frame header, as `makepkg`, `tar --zstd`, and `zstd < file` do) at levels `3`-`4` or `16`-`21` (with `--zstd-high` / `-6`). Standalone file commands like `zstd file.tar` embed a content size and are not expanded.
- **`xz` expansion** only targets streams whose preset, integrity check, and block size `ndelta` can identify and reproduce byte for byte via `ndelta-xz`. Small single-block streams written by multithreaded `xz` defaults (for example under `xz` 5.8 without `-T1`) may not match and fall back to raw diffing.

To check whether a top-level container layer was used, run `ndelta info DELTA` and look for `containers` in `format` (its absence does not rule out nested container layers).

## Slow decodes on `xz` and high-level `zstd`

Level 6 (unless `--no-xz-high` / `--no-zstd-high`), and levels 2-5 with `--xz-high` or `--zstd-high`, expands recognized `.xz` streams and pipe-written `zstd` level 16-21 frames, recompressing changed streams byte for byte on decode (roughly `xz -6e` speed for `.xz`, 1-6 MB/s for high-level zstd). Smaller deltas can trade off against minutes of CPU work at gigabyte scale, and `--max-slowdown` does not limit archive expansion.

`--max-output` (`DecodeOptions::max_output`) and `--max-memory` (`DecodeOptions::max_memory`) cap output size and memory, not wall-clock time. Because `--no-xz` and `--no-zstd` are encoder-side flags, services decoding untrusted deltas should pair output and memory caps with a subprocess timeout, or build the Rust decoder without the `xz` and `zstd` Cargo features so such deltas fail immediately with `Error::MissingFeature`. See [Decode untrusted deltas safely](../how-to/untrusted-deltas.md).

## Wrong base without `--check`

Integrity checks (`--check` / `Options::check(true)`) append a 4-byte checksum (XXH64's low 32 bits, 5 bytes on the wire including its 1-byte wrapper tag) of the rebuilt output and default to off so tiny patches stay minimal. Most wrong-base decodes fail with `Error::Corrupt` or `Error::Truncated`, but single-region splice deltas can succeed and emit silent wrong bytes unless verified by `--check` or an external hash of the rebuilt file.

`decode_stream` verifies the checksum only after writing all bytes, returning `Error::Mismatch` at the end; callers must stage streamed output and discard it on error (the CLI handles this via a temporary file).

## Streaming mode trade-offs

`--stream` (`encode_stream`) requires a single `BASE` (not a multi-version history) and a regular `NEW` file with a known byte length (not stdin `-`). Above two segments (16 MiB by default), it skips whole-file executable filters and container layers (changed zip entries up to `archive-max-plain` still expand), so executable and non-zip archive deltas can be larger than in-memory ones.

For configurable memory/time limits and 32-bit/`no_std` platform details, see [Limits and how to change them](../reference/limits.md) and [Cargo features and platforms](../reference/cargo-features.md).
