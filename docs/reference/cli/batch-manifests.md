---
title: Batch manifests (--list)
description: Complete specification for ndelta encode --list and decode --list manifests, covering TSV, JSONL, JSON arrays, dependency scheduling, and error handling.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli/batch-manifests
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - batch list format
    - ndelta list
    - tsv manifest
    - json manifest
  prev: ./info.md
  next: ./json-and-env.md
---

# Batch manifests (`--list`)

Both `ndelta encode --list FILE` and `ndelta decode --list FILE` read the exact same manifest format (`FILE` or `-` for stdin), executing all items in one process across `--threads` worker threads.

`--list` is incompatible with positional file paths, `-d`, and `-o`. It never prompts for overwrites: existing outputs are refused unless `-f` / `--force` is passed.

## Format auto-detection

`ndelta` strips a leading UTF-8 BOM (if present) and trailing `\r` on each line, then detects the format automatically:

- **Top-level JSON array:** If the first non-empty line begins with a JSON array (`[ ... ]`), the entire manifest is parsed as one JSON array of item objects. Broken top-level JSON syntax aborts the run before executing any item.
- **Line mode (TSV and JSONL):** Otherwise, the manifest is parsed line by line. Empty lines are skipped, and TSV rows and JSON objects can be freely mixed in the same file.

!!! tip "Escaping TSV filenames starting with brackets or braces"
    If a literal TSV `BASE` path starts with `[` or `{` (such as `{"...`, `[]`, or `{}`), prefix it with `./` so it is never mistaken for JSON.

## TSV format (simple pairs)

Each non-empty line has exactly three tab-separated fields:

```text
BASE<TAB>NEW<TAB>DELTA
```

- Paths resolve relative to the current working directory.
- `encode --list` reads `BASE` and `NEW` and writes `DELTA`.
- `decode --list` reads `BASE` and `DELTA` and writes `NEW`.
- There is no `#` comment syntax. Whitespace-only lines, missing columns, extra tabs, and empty fields fail that line.
- For paths containing literal tab characters, use JSONL or a JSON array.

## JSONL and JSON array format

Use JSON objects for multi-version histories, earlier `-d` deltas, mixed batches, or filenames containing tabs.

### Single-base object

```json
{"base": "v1.bin", "new": "v2.bin", "delta": "d2.nd"}
```

### History object

```json
{
  "earlier": ["v1.bin", {"delta": "d2.nd"}],
  "new": "v3.bin",
  "delta": "d3.nd"
}
```

### Schema fields

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `base` | `string` | Either `base` or `earlier` | Path to a single base file. Mutually exclusive with `earlier`. |
| `earlier` | `(string \| {"delta": string})[]` | Either `base` or `earlier` | Prior versions listed **oldest first**. Plain strings are full files; `{"delta": "PATH"}` objects are deltas rebuilt from preceding entries. `earlier[0]` must be a full file string. |
| `new` | `string` | Yes | Path to the target version (input on `encode`, output on `decode`). |
| `delta` | `string` | Yes | Path to the delta file (output on `encode`, input on `decode`). |

Unknown fields, empty strings, missing required fields, or passing both `base` and `earlier` mark that item as failed without stopping valid sibling items.

## Dependency ordering and concurrency

Before spawning workers, `ndelta` resolves every item's inputs and outputs (resolving relative paths and symlinked existing parent directories; hard links and case-only differences on case-insensitive filesystems are not deduplicated) and schedules dependencies automatically:

- **Independent items** run concurrently across `--threads` workers.
- **Read-after-write (RAW):** If a later item reads a path written by an earlier item (for example item 1 writes `ch1.nd` and item 2 uses `{"delta": "ch1.nd"}`), item 2 waits until item 1 completes.
- **Write-after-read (WAR):** If a later item overwrites a path read by an earlier item (with `-f`), the writer waits until all earlier readers finish.
- **Write-after-write (WAW):** Duplicate regular-file outputs execute in manifest order. Parallel writes to discard sinks (`/dev/null`) run without serializing; shared pipes remain ordered.
- **Failed producers:** If an earlier producer fails, downstream readers depending on its output are skipped with an error instead of reading stale data. Retrying a partially written chain requires `-f`.
- **In-place decode:** `NEW == BASE` on `decode -f --list` is safe when temporary files can be created in the output directory; parent directories of every output must already exist.

## Error reporting and exit status

All valid items in a parsed manifest are attempted:

- Malformed TSV/JSONL lines and schema-invalid elements inside a valid JSON array count as failed items; other items still run.
- Failed items leave their target untouched when writing via a temporary file (in a directory that denies temporary files, the `-f` direct-write fallback can leave a partial target on a mid-write I/O failure).
- In text mode, each failure prints `LIST:LINE: ERROR` (or `LIST:LINE (item N): ERROR` for JSON arrays) to stderr.
- With `--json`, all failures collect under `failed[]` on stdout (see [JSON schemas](./json-and-env.md#json-output)).
- Exit code is `0` only if every item succeeded, and `1` if one or more items failed (or if top-level JSON array syntax failed to parse).
