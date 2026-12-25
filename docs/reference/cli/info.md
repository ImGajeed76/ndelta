---
title: ndelta info
description: Complete reference for ndelta info, comparing base-free header inspection, two-argument header inspection, and full --decode verification.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli/info
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - ndelta info
    - info flags
    - info decode
  prev: ./decode.md
  next: ./batch-manifests.md
---

# `ndelta info`

Inspect a delta's size, rebuilt size, integrity check flag, outer layers, required Cargo features, and history depth.

```text
ndelta info [options] [BASE] DELTA
ndelta info --decode [options] EARLIER... DELTA
```

## Inspection modes

`ndelta info` defaults to fast **header-only** inspection without decoding. Pass `--decode` when you want full verification or the exact rebuilt size of a multi-version history delta.

| Form (`ndelta info ...`) | Reads `BASE` | `rebuilds` | Checksum |
| --- | --- | --- | --- |
| `DELTA` | No | Self-sized layers only* | Not checked |
| `BASE DELTA` | Size only | Single-base deltas (`unknown` for histories) | Not checked |
| `--decode EARLIER... DELTA` | Full decode | Always exact (output discarded) | Verified if present |

\*Without `BASE`, `rebuilds` is known from headers for containers, DEX/class container remaps, fonts, base64, standalone zstd, and Mach-O/call-site filters wrapping one of those. Even with `--decode`, an unchecked delta (encoded without `--check`) can still decode against a wrong base.

## Options

### Header-only and general options

| Option | Default | Description |
| --- | --- | --- |
| `--json` | off | Print one JSON object to stdout (including errors). See [JSON schemas](./json-and-env.md#json-output). |
| `-q` | off | Suppress stderr notes (accepted though hidden from `info --help`). |
| `-vv` | off | Print debug trace lines on stderr (same as `NDELTA_LOG=debug`). |
| `--color WHEN` | `auto` | Control stderr ANSI color: `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print `info` help and exit `0`. |

### Full-decode options (`--decode`)

Without `--decode`, passing `--threads`, `--max-output`, or `--max-memory` is ignored with a stderr note (`note:` on a TTY, `ndelta:` when piped) unless `-q` is set. Passing `-d` or multiple earlier versions without `--decode` exits `2`.

| Option | Default | Description |
| --- | --- | --- |
| `--decode` | off | Decode `DELTA` (and any earlier versions) to compute the exact rebuilt size and verify integrity. Requires at least `BASE` and `DELTA`. |
| `-d DELTA` | - | Earlier history entry as a delta (requires `--decode`). Repeatable. |
| `--threads N` | adaptive (up to all cores) | Max worker threads during `--decode`. |
| `--max-output SIZE` | unlimited | Cap rebuilt size during `--decode` (also caps rebuilt earlier versions). |
| `--max-memory SIZE` | unlimited | Cap extra decode memory during `--decode` (earlier rebuilt versions count too). |

## Output fields

Human-readable output prints five aligned fields:

| Field | Meaning |
| --- | --- |
| `delta` | Delta file size (always shown, including when `DELTA` is `-` stdin). |
| `rebuilds` | Rebuilt size in bytes, or one of three `unknown (...)` messages: `unknown (pass BASE to compute)` when `BASE` was omitted on a base-relative delta, `unknown (pass --decode with earlier versions)` for history deltas without `--decode`, or `unknown (needs optional features)` when a required feature was omitted from the build. |
| `check` | `yes (verified on decode)` if encoded with `--check`, otherwise `none`. |
| `format` | Human-readable outer layer chain in wire order (for example `fast copies and literals`, `containers (expanded archives/streams)`, `history, fast copies and literals`). |
| `requires` | Base or history version count needed, plus any optional [Cargo features](../cargo-features.md) found in outer headers. |

## Header-only caveats

!!! warning "Header inspection is not validation"
    - **No magic number:** Format version 1 has no separate magic header, so arbitrary non-delta bytes may parse as a single splice when `BASE` is omitted, and splice bounds or negative lengths cannot be checked without `BASE`. Exit `0` from `ndelta info` without `--decode` does not prove a file is a valid delta for a given base.
    - **Nested layers:** `features` inspects outer headers (including the word layer's inner core delta and segmented archive entries), not layers nested inside font, call-site, base64, or container deltas. Test compatibility against your actual trimmed decoder build or run `ndelta info --decode` with the real base.
