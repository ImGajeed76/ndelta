---
title: JSON, environment, and exit codes
description: Exact --json output schemas with field types, NDELTA_* environment variables, color precedence, and CLI exit status codes.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli/json-and-env
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - ndelta json
    - json schema
    - ndelta env
    - exit codes
  prev: ./batch-manifests.md
  next: ../rust-api.md
---

# JSON, environment, and exit codes

## JSON output

`--json` prints one compact JSON object on a single line to stdout (including errors) and disables ANSI color. Examples below are pretty-printed for readability.

Single-file `encode --json` and `decode --json` require `-o PATH` pointing to a real file so the JSON report never collides with raw binary bytes on stdout (`--list --json` and `info --json` do not take `-o`).

=== "encode"
    ```json
    {
      "output": "v2.nd",
      "base_bytes": 404,
      "new_bytes": 414,
      "delta_bytes": 16,
      "ratio": 0.038647,
      "seconds": 0.000737,
      "level": 3
    }
    ```

    | Field | Type | Description |
    | --- | --- | --- |
    | `output` | `string` | Output file path passed to `-o`. |
    | `base_bytes` | `integer` | `BASE` size in bytes (with a history, byte length of the last earlier version, rebuilt if given as `-d DELTA`). |
    | `new_bytes` | `integer` | `NEW` size in bytes. |
    | `delta_bytes` | `integer` | Written delta size in bytes. |
    | `ratio` | `number` | `delta_bytes / max(new_bytes, 1)` (6 decimal places). |
    | `seconds` | `number` | Elapsed wall time in seconds (6 decimal places). |
    | `level` | `integer` | Compression level (`0`-`6`). |

=== "decode"
    ```json
    {
      "output": "rebuilt.md",
      "base_bytes": 404,
      "delta_bytes": 16,
      "new_bytes": 414,
      "seconds": 0.000150
    }
    ```

    | Field | Type | Description |
    | --- | --- | --- |
    | `output` | `string` | Output file path passed to `-o`. |
    | `base_bytes` | `integer \| null` | `BASE` size in bytes (with a history, byte length of the last earlier version, or `null` if an unreferenced `-d DELTA` could not be rebuilt). |
    | `delta_bytes` | `integer \| null` | `DELTA` size in bytes, or `null` for stdin (`-`) or a pipe. |
    | `new_bytes` | `integer` | Rebuilt output size in bytes. |
    | `seconds` | `number` | Elapsed wall time in seconds (6 decimal places). |

=== "encode/decode --list"
    ```json
    {
      "items": 2,
      "failed": [
        {
          "line": 2,
          "item": 2,
          "error": "missing.bin: no such file"
        }
      ],
      "seconds": 0.000379
    }
    ```

    | Field | Type | Description |
    | --- | --- | --- |
    | `items` | `integer` | Total manifest items attempted (TSV/JSONL lines or JSON array elements). |
    | `failed` | `object[]` | Failed items (`[]` when all items succeed). |
    | `failed[].line` | `integer` | 1-based line number in the manifest. |
    | `failed[].item` | `integer` *(optional)* | 1-based element index; present only for JSON array manifests. |
    | `failed[].error` | `string` | Error message for the failed item. |
    | `seconds` | `number` | Elapsed wall time in seconds (6 decimal places). |

=== "info"
    ```json
    {
      "delta_bytes": 16,
      "rebuilds_bytes": 414,
      "checked": false,
      "layers": ["fast layout"],
      "features": [],
      "versions_needed": 1
    }
    ```

    | Field | Type | Description |
    | --- | --- | --- |
    | `delta_bytes` | `integer` | `DELTA` size in bytes (always populated, including from stdin). |
    | `rebuilds_bytes` | `integer \| null` | Rebuilt size in bytes, or `null` if `BASE` is omitted on a delta needing it, required earlier versions are omitted, or a required Cargo feature was left out of the build. |
    | `checked` | `boolean` | Whether the delta includes a `--check` integrity checksum. |
    | `layers` | `string[]` | Outer layer descriptions in wire order. |
    | `features` | `string[]` | Outer header [Cargo features](../cargo-features.md) required to decode (does not inspect nested layers inside font, call-site, base64, or container deltas). |
    | `versions_needed` | `integer` | Number of earlier versions required (`1` for single-base deltas). |

=== "errors"
    Runtime error (exit `1`; `--list` item failures return the batch object above):

    ```json
    {
      "error": "cannot read DELTA 'missing.nd': no such file"
    }
    ```

    Usage error (exit `2`):

    ```json
    {
      "error": "--json prints a summary on stdout: write the output to a file with -o PATH",
      "usage": true
    }
    ```

    | Field | Type | Description |
    | --- | --- | --- |
    | `error` | `string` | Human-readable error message. |
    | `usage` | `boolean` *(optional)* | Present and `true` only on exit `2` usage errors. |

## Environment variables

Command-line flags always override environment variables, and `ndelta` never reads a configuration file.

| Variable | Accepted values | Equivalent / behavior |
| --- | --- | --- |
| `NDELTA_COLOR` | `always`/`yes`/`force`, `never`/`no`/`none`, `auto`/`tty`/`if-tty` | Same as `--color`. Invalid values print a stderr note and are ignored. |
| `NDELTA_THREADS` | Non-negative integer | Same as `--threads`. Invalid values fail with exit `2`. |
| `NDELTA_LOG` | `debug`, `trace` | Same as `-vv` (prints stderr debug trace lines). Other values are ignored. |
| `NO_COLOR` | Any non-empty string | Disables ANSI color under `--color auto`. |
| `CLICOLOR_FORCE` | Any non-empty string | Forces ANSI color under `--color auto` when `NO_COLOR` is unset or empty. |
| `COLUMNS` | Integer `>= 20` | Stderr wrap width (default: terminal width or `80`). Invalid or `< 20` values are ignored. |

Color precedence from highest to lowest:

1. `--json` (always off)
2. `--color`
3. `NDELTA_COLOR`
4. `NO_COLOR`
5. `CLICOLOR_FORCE`
6. Terminal detection (stderr is a TTY and `TERM != dumb`)

## Exit status

| Code | Meaning |
| --- | --- |
| `0` | Success (including when a downstream pipe reader closes stdout early). |
| `1` | Runtime failure: I/O error, refused overwrite, corrupt/truncated/mismatched delta, `--max-output` or `--max-memory` exceeded, missing Cargo feature or earlier history version, or one or more failed `--list` items. |
| `2` | Usage error: unknown command or flag, missing or conflicting arguments, invalid option value, or binary output to a TTY without `-o`. |

When stdout is a pipe and the downstream reader closes early (for example `ndelta decode base.bin patch.nd | head -c 64`), `ndelta` exits `0` deliberately instead of failing with `SIGPIPE`. Under `set -o pipefail`, a downstream command that exits non-zero still fails the pipeline.
