---
title: ndelta encode
description: Complete flag reference for ndelta encode, covering levels 0-6, streaming, archive tuning, history bounds, and layer switches.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli/encode
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: published
  aliases:
    - ndelta encode
    - encode flags
    - layer switches
    - history flags
  prev: ../cli.md
  next: ./decode.md
---

# `ndelta encode`

Create a delta that rebuilds `NEW` from `BASE` (or from an `EARLIER...` version history), or batch-encode multiple items from a manifest.

```text
ndelta encode [options] BASE NEW [-o DELTA]
ndelta encode [options] EARLIER... NEW [-o DELTA]
ndelta encode [options] --list FILE
```

## Compression levels

Pass `-0` through `-6` or `--level N` (default `-3`). Decoders do not need to know which level was used; output bytes are deterministic across platforms and `--threads` counts. See [Choose a compression level](../../how-to/choose-a-level.md) for benchmark guidance.

| Level | Coder & parser | Default layers | Slowdown cap |
| --- | --- | --- | --- |
| `-0` | Raw literals and varint copies (no entropy coding) | None | - |
| `-1` | Greedy parse + fast tANS | `jvm` (bare `.dex`) | `125` |
| `-2` | Hash + DP + text suffix array + fast tANS | `jvm`, `containers` (cost-weighted, adds `.apk`/`.jar`), `base64`, `zstd-after` | `125` |
| `-3` | Default balanced parse + fast tANS / range fallback | `jvm`, `containers`, `fonts`, `base64`, plus core `codesign` & `call-sites` | `125` |
| `-4` | Full suffix array + adaptive range coding | Same as `-3` | `150` |
| `-5` | Deeper DP + full suffix array + adaptive range | Same as `-3` + `words` | `400` |
| `-6` | Deepest search + context mixing (`cm`) | Same as `-5` + `cm`, `xz-high`, `zstd-high` | `1000` |

## Input, output, and integrity

| Option | Default | Description |
| --- | --- | --- |
| `-o PATH` | stdout | Write delta atomically to `PATH` (default when stdout is non-TTY; `-` forces stdout even on a TTY). |
| `-f`, `--force` | off | Overwrite existing output without prompting. Required to overwrite non-interactively and with `--list`. |
| `-d DELTA` | - | Pass an earlier history version as a delta rebuilt from preceding entries. Repeatable. |
| `--check` | off | Append a 4-byte XXH64-low32 integrity checksum (5 bytes on the wire including tag) verified automatically on decode. |
| `--list FILE` | - | Batch-encode from a TSV, JSONL, or JSON array manifest (`FILE` or `-`), writing each item's `DELTA`. Incompatible with positional paths, `-d`, and `-o`. See [Batch manifests](./batch-manifests.md). |
| `--stream` | off | Encode `NEW` in bounded-memory windows (default 8 MiB segments; bases over 2 GiB indexed one 2 GiB window at a time). `NEW` must be a regular file (not stdin or a pipe), and only a single `BASE` is supported. See [Streaming behavior](#streaming-behavior). |

## Archive and compression tuning

| Option | Default | Description |
| --- | --- | --- |
| `--xz-high` | off (on at `-6`) | Expand recognized `.xz` streams below `-6` (from `-2`; archives stay compressed at `-0` and `-1`). |
| `--zstd-high` | off (on at `-6`) | Expand pipe-written `zstd` level 16-21 frames (such as `makepkg` / `tar --zstd` / `.pkg.tar.zst`) below `-6` (from `-2`; note that `-2` still weighs decode time against size, so use `-3` or higher to keep expanded frames reliably). |
| `--no-xz-high` | off | At `-6`, skip expanding `.xz` streams for faster decode. |
| `--no-zstd-high` | off | At `-6`, skip expanding pipe-written `zstd` level 16-21 frames (levels 3-4 still expand). |
| `--words` | off (on at `-5`, `-6`) | Enable base-vocabulary text rewriting at `-1` through `-4` where it shrinks output. |
| `--zstd-after` | off (on at `-2`) | From `-1` up, code mostly new binary data (such as fonts with new outlines) as one `zstd` frame after the base where clearly smaller (up to `zstd-after-max`). |
| `--big-streams` | off | Raise compressed-stream expansion limits from 256 MiB per stream / 1 GiB total to 4 GiB / 4 GiB total (32-bit stays 256 MiB), using a few× plain size in encode and decode RAM. Bypasses `archive-stream-from`. |
| `--max-slowdown PCT\|none` | by level | Pick a smaller coding only if its modelled decode time stays within `PCT`% of the fastest candidate (`-1`..`-3`: `125`, `-4`: `150`, `-5`: `400`, `-6`: `1000`; `100`-`65535`, or lowercase `none` for no cap). Levels 1-3 still price slower codings against size; for size first, use `-5` or `-6` with `none`. Does not limit archive expansion, the font layer, or `-6` binary context mixing. |
| `--limit NAME=VALUE` | defaults | Raise, lower, or remove (`none` where allowed) one of the 15 advanced encoder limits; repeatable (`-vv` logs active overrides). See [Limits](../limits.md). |

## History bounds

These flags limit how much of `EARLIER...` the encoder inspects and references. The immediately preceding version is always available; bounds apply to older versions before it.

| Option | Default | Description |
| --- | --- | --- |
| `--history-window N\|all` | `all` | Consider at most `N` earlier versions besides the previous one (`0`: only the previous version; `all`: every version given). Bounds encode time and memory on long histories. |
| `--history-bytes SIZE\|all` | `1G` | Cap total bytes of earlier versions considered besides the previous one, newest first (`0`: only the previous version; `all`: unlimited). |
| `--history-refs N\|all` | `7` | Reference at most `N` earlier versions besides the previous one in the delta (`0`: none; `all`: unlimited). Bounds joined-encode cost and per-copy overhead. |

## Layer switches

Disable individual transform layers to match a trimmed decoder built without those [Cargo features](../cargo-features.md). See [Build a smaller decoder](../../how-to/trim-binary-size.md).

| Flag | Matching Cargo feature | Effect when set |
| --- | --- | --- |
| `--no-containers` | `containers` | Leave archives and compressed streams unexpanded (also suppresses `corrections` and `xz`). |
| `--no-xz` | `xz` | Leave `.xz` streams compressed. |
| `--no-zstd` | `zstd` | Leave `zstd` frames compressed (including standalone `--zstd-after` frames). |
| `--no-jvm` | `jvm` | Skip Android DEX and Java `.class` table renumbering. |
| `--no-corrections` | `corrections` | Expand only standard zlib-written deflate streams. |
| `--no-cm` | `cm` | Disable context mixing at `-6` (uses `-5`'s literal coder instead). |
| `--no-fonts` | `fonts` | Leave TrueType `glyf`/`loca` outlines untransformed. |
| `--no-base64` | `base64` | Leave base64 text encoded. |
| `--no-words` | `words` | Disable base-vocabulary text rewriting at `-5` and `-6`. |

## Threads, logging, and help

| Option | Default | Description |
| --- | --- | --- |
| `--threads N` | all cores (`0`) | Max worker threads (`0` = all cores). Output bytes are identical for any `N`. In `--list` mode, sets concurrent manifest workers. |
| `--json` | off | Print one JSON summary object to stdout (including errors); requires `-o PATH` pointing to a file except with `--list`. See [JSON schemas](./json-and-env.md#json-output). |
| `-q` | off | Suppress stderr summary, progress bar, and notes (overrides `-v` for summary; `-vv` still logs debug traces). |
| `-v`, `-vv` | off | `-v`: print summary even when stderr is not a terminal. `-vv`: also print debug trace lines (active limits, temp files, layer choices). |
| `--color WHEN` | `auto` | Control stderr ANSI color: `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print common `encode` options and exit `0`. |
| `--help-all` | - | Print all `encode` options including tuning, history limits, layer switches, and all 15 `--limit` knobs; exit `0`. |

## Streaming behavior

On 64-bit Unix and Windows, `ndelta encode` memory-maps large regular `BASE` files automatically (private copy-on-write mapping). With `--stream`:

- If `NEW` is shorter than two segments (**16 MiB** at the default `stream-segment-log=23`), `ndelta` encodes it in memory with normal layers, so `--stream` is safe on mixed file sizes.
- At or above two segments, `NEW` is read in 8 MiB segments and whole-file executable filters and non-zip container layers are skipped (changed zip entries up to `archive-max-plain` still expand from `-2`).
- `NEW` must be a regular file with a known byte length (not stdin `-` or `<(cmd)`), and multi-version histories are not supported in streaming mode.
