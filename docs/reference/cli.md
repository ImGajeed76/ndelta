---
title: CLI reference
description: Commands, flags, JSON schemas, environment variables, and exit codes for the ndelta CLI.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 8m
  status: draft
  aliases:
    - ndelta cli
    - ndelta flags
    - ndelta options
    - ndelta json
    - ndelta exit codes
  prev: ../explanation/known-issues.md
  next: ./rust-api.md
---

# CLI reference

```text
ndelta <command> [options] ...
ndelta help [command]
ndelta --help | -h
ndelta --version | -V
```

| Command | Summary |
| --- | --- |
| `encode` | Write a delta from `BASE` (or history) to `NEW`, or `--list`. |
| `decode` | Rebuild `NEW` from `BASE` (or history) and `DELTA`, or `--list`. |
| `info` | Print rebuilt size, check status, layers, required features, and history depth. |
| `completions` | Print `bash`, `zsh`, or `fish` completions (hidden). |
| `manpage` | Print `ndelta(1)` roff man page (hidden). |

Long options accept `--opt VALUE` or `--opt=VALUE`; `-q`, `-v`, `-f` combine (`-qf`, `-vv`); `--` ends options. `SIZE` arguments accept bytes or an integer with a case-insensitive `K`/`M`/`G`/`T` (1024-based) suffix (`KiB`/`MiB`/`GiB`/`TiB` are rejected). Options belonging to another subcommand are accepted with a stderr `note:` unless `-q` is set (they do not exit `2`). By default, `encode` and `decode` print a summary line only when stderr is a TTY.

## `ndelta encode`

```text
ndelta encode [options] BASE NEW [-o DELTA]
ndelta encode [options] EARLIER... NEW [-o DELTA]
ndelta encode [options] --list FILE
```

| Option | Default | Description |
| --- | --- | --- |
| `-0` .. `-6`, `--level N` | `-3` | Level (`0` fastest decode / raw, `6` smallest). See [Choose a compression level](../how-to/choose-a-level.md). |
| `-o PATH` | stdout (non-TTY) | Output path (`-` for stdout). |
| `-f`, `--force` | off | Overwrite existing output without prompting (required to overwrite non-interactively and with `--list`). |
| `-d DELTA` | - | Earlier history entry as a delta rebuilt from preceding entries. |
| `--threads N` | all cores | Max worker threads (`0` = all cores); output bytes are identical for any `N`. In `--list` mode, worker count (default: all cores). |
| `--list FILE` | - | Batch-encode from a TSV (`BASE<TAB>NEW<TAB>DELTA`) or JSON/JSONL manifest (`FILE` or `-`), writing `DELTA`; requires `-f` to overwrite existing outputs. |
| `--stream` | off | Windowed bounded-memory read of `NEW` (`BASE` is memory-mapped copy-on-write on 64-bit Unix and Windows when large enough); inputs shorter than two segments (16 MiB default) encode in memory with normal layers, while larger inputs skip whole-file archive/executable layers (changed zip entries up to `archive-max-plain` still expand from `-2`). `NEW` must be a regular file (not stdin or a pipe such as `<(cmd)`: its length is needed first); single base only. Segment and window defaults are tunable via `--limit`. |
| `--xz-high` | off (on at `-6`) | Expand recognized xz streams (`.tar.xz`) below `-6` (from `-2`: archives stay compressed at `-0` and `-1`). |
| `--zstd-high` | off (on at `-6`) | Expand pipe-written zstd tool levels 16-21 (such as `makepkg` / `tar --zstd` / `.pkg.tar.zst`) below `-6` (from `-2`: archives stay compressed at `-0` and `-1`). |
| `--no-xz-high` | off | `-6` without expanding xz streams (decodes at the speed of lower levels). |
| `--no-zstd-high` | off | `-6` without expanding pipe-written zstd tool levels 16-21 (levels 3-4 still expand). |
| `--words` | off (on at `-5`, `-6`) | Rewrite text with the base's vocabulary at `-1` to `-4` too, where smaller. |
| `--zstd-after` | off (on at `-2`) | From `-1` up, code mostly new binary data (such as fonts with new outlines) as one zstd frame after the base where clearly smaller (up to `zstd-after-max`). |
| `--big-streams` | off | Expand compressed streams up to 4 GiB plain text, 4 GiB total (default 256 MiB / 1 GiB; 32-bit stays 256 MiB), using a few× plain size in encode and decode memory. |
| `--max-slowdown PCT\|none` | `-1` to `-3`: `125`, `-4`: `150`, `-5`: `400`, `-6`: `1000` | Take a smaller coding only if its modelled decode time is `<= PCT`% of the fastest candidate (`100`-`65535`, or lowercase `none` for no cap). `-1` to `-3` still price slower codings in size; for size first, use `-5` or `-6` with `none`. Does not limit archive expansion, the font layer, or `-6` binary context mixing. |
| `--limit NAME=VALUE` | defaults | Raise, lower, or remove (lowercase `none` where allowed) one of the 15 encoder limits; repeatable (`-vv` logs active overrides). See [Limits and how to change them](./limits.md). |
| `--history-window N\|all` | `all` | Earlier versions considered besides the one before (`0`: only the version before; `all`: every version given). Bounds encode time and memory on long histories. |
| `--history-bytes SIZE\|all` | `1G` | Max total bytes of earlier versions considered besides the one before, nearest first (`0`: only the version before; `all`: unlimited). Bounds encode memory on huge files. |
| `--history-refs N\|all` | `7` | Max earlier versions a delta may name besides the one before (`0`: none; `all`: unlimited). Bounds joined-encode cost and per-copy overhead. |
| `--check` | off | Append 5-byte integrity check of `NEW`. |
| `--json` | off | JSON summary to stdout (requires `-o PATH` pointing to a file, except with `--list`). |
| `-q` | off | Suppress stderr summary, progress, and notes (overrides `-v` for summary; `-vv` still prints debug logs). |
| `-v`, `-vv` | off | `-v`: summary on non-TTY stderr; `-vv`: plus stderr debug logs. |
| `--color WHEN` | `auto` | `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print common `encode` help; exit `0`. |
| `--help-all` | - | Print full `encode` help including tuning, history limits, layer switches, and all 15 `--limit` knobs; exit `0`. |

### Layer switches

Disable transform layers matching [Cargo features](./cargo-features.md):

| Flag | Feature | Effect |
| --- | --- | --- |
| `--no-containers` | `containers` | Leave archives and compressed streams unexpanded. |
| `--no-xz` | `xz` | Leave xz streams compressed. |
| `--no-zstd` | `zstd` | Leave zstd frames compressed (including standalone `--zstd-after` frames). |
| `--no-jvm` | `jvm` | Skip DEX/Java class renumbering. |
| `--no-corrections` | `corrections` | Expand only zlib-written deflate streams. |
| `--no-cm` | `cm` | Disable context mixing at `-6`. |
| `--no-fonts` | `fonts` | Leave TrueType outlines untransformed. |
| `--no-base64` | `base64` | Leave base64 text encoded. |
| `--no-words` | `words` | Disable base vocabulary coding (default on at `-5`, `-6`). |

## `ndelta decode`

```text
ndelta decode [options] BASE DELTA [-o NEW]
ndelta decode [options] EARLIER... DELTA [-o NEW]
ndelta decode [options] --list FILE
```

| Option | Default | Description |
| --- | --- | --- |
| `-o PATH` | stdout (non-TTY) | Output path (`-` for stdout). |
| `-f`, `--force` | off | Overwrite existing output without prompting (required to overwrite non-interactively and with `--list`). |
| `-d DELTA` | - | Earlier history entry as a delta rebuilt from preceding entries. |
| `--threads N` | adaptive (up to all cores) | Max worker threads (`0` = default); in `--list` mode, worker count (default: all cores). |
| `--max-output SIZE` | unlimited | Refuse deltas rebuilding `> SIZE` bytes before decoding (per item with `--list`). Set with `--max-memory` for untrusted deltas. |
| `--max-memory SIZE` | unlimited | Refuse deltas needing more than `SIZE` bytes of memory besides the output, `BASE`, what its archives expand to and fixed tables (per item with `--list`): expanded archives, xz/zstd tables to compress them again, copies of `BASE` by layers. |
| `--list FILE` | - | Batch-decode from a TSV (`BASE<TAB>NEW<TAB>DELTA`) or JSON/JSONL manifest (`FILE` or `-`), writing `NEW`; requires `-f` to overwrite existing outputs. |
| `--json` | off | JSON summary to stdout (requires `-o PATH` pointing to a file, except with `--list`). |
| `-q` | off | Suppress stderr summary, progress, and notes. |
| `-v`, `-vv` | off | `-v`: summary on non-TTY stderr; `-vv`: plus stderr debug logs. |
| `--color WHEN` | `auto` | `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print help; exit `0`. |

### Batch list format

Both `encode --list` and `decode --list` take the exact same manifest format (auto-detected):

- **TSV** (simple single-base pairs): `BASE<TAB>NEW<TAB>DELTA`, paths resolved relative to the current directory (leading UTF-8 BOM stripped). Trailing `\r` is stripped; only empty lines are skipped (no `#` comments; whitespace-only lines and empty columns fail). To avoid JSON auto-detection for a literal TSV path starting with `[` or `{` (such as `{"...`, `[]`, or `{}`), prefix it with `./`.
- **JSONL or JSON array** (for multi-version histories, earlier `-d` deltas, mixed batches, or paths containing tabs): either one JSON object per line (freely mixable with TSV lines) or a top-level JSON array `[ ... ]`:
  - Single base: `{"base": "v1.bin", "new": "v2.bin", "delta": "d2.nd"}`
  - History: `{"earlier": ["v1.bin", {"delta": "d2.nd"}], "new": "v3.bin", "delta": "d3.nd"}` (`earlier` entries are oldest first; strings are full files and `{"delta": "PATH"}` objects are deltas; `earlier[0]` must be a full file).
- **Automatic dependency ordering:** independent items run in parallel across `--threads` workers; read-after-write, write-after-read, and duplicate-output dependencies between items in the same manifest wait automatically (resolving relative paths and existing parent directories; hard links and case-only differences are not deduplicated). If a producer fails, dependent readers are skipped with an error (retrying a partly written chain requires `-f`).
- Incompatible with positional paths, `-d`, and `-o`.
- Refuses to overwrite existing outputs unless `-f`/`--force` is passed (never prompts). Writes atomically via rename (`NEW == BASE` on decode is safe with `-f`; parent directories of the output must exist).
- All valid items in a parsed manifest are attempted (malformed TSV/JSONL lines and schema-invalid JSON array elements count as failed items; broken top-level JSON array syntax aborts before running any item). Failures skip writing that item's output, print `LIST:LINE: ERROR` (with `(item N)` for JSON arrays) to stderr (or populate `failed` under `--json`), and exit `1`.

## `ndelta info`

```text
ndelta info [options] [BASE] DELTA
ndelta info --decode [options] EARLIER... DELTA
```

| Option | Default | Description |
| --- | --- | --- |
| `--json` | off | JSON output to stdout. |
| `-q` | off | Suppress stderr notes (hidden from `info --help`, accepted). |
| `-v`, `-vv` | off | `-vv` logs debug lines on stderr. |
| `--color WHEN` | `auto` | `always`, `never`, or `auto`. |
| `-h`, `--help` | - | Print help; exit `0`. |
| `--decode` | off | Decode `DELTA` (and any earlier versions) to compute exact rebuilt size. Required when passing a history (`EARLIER...` or `-d`); requires at least `BASE` and `DELTA`. |
| `-d DELTA` | - | Earlier history entry as a delta (requires `--decode`). |
| `--threads N` | adaptive (up to all cores) | Max worker threads when `--decode` is set. |
| `--max-output SIZE` | unlimited | Max rebuilt size when `--decode` is set. |
| `--max-memory SIZE` | unlimited | Max extra decode memory when `--decode` is set (earlier versions rebuilt count too). |

By default, `ndelta info [BASE] DELTA` is a fast **header report** without decoding. `BASE` is optional: pass `ndelta info DELTA` alone to inspect format, check flag, required features, and history depth without fetching earlier versions (`rebuilds` is still reported from headers for container, DEX/class container remap, font, base64, standalone zstd, and Mach-O/call-site filters wrapping one of those; otherwise it prints `unknown (pass BASE to compute)` for core/raw/splice/word/filter deltas, `unknown (pass --decode with earlier versions)` for histories, and `unknown (needs optional features)` if a Cargo feature was omitted from the build). Because format version 1 has no magic header, arbitrary non-delta bytes may parse as a splice when `BASE` is omitted, and splice bounds or negative lengths cannot be checked without `BASE`; exit `0` from `info` without `--decode` does not prove a file is a valid delta for a given base. Without `--decode`, `info` does not verify that `BASE` matches `DELTA` or run integrity checks, and `features` omits layers nested inside font, call-site, base64, or container deltas; `--threads`, `--max-output`, and `--max-memory` are ignored with a stderr note (`note:` on a terminal, `ndelta:` when piped) unless `-q` is set. Pass `--decode` with `EARLIER...` (or a single `BASE`) to decode `DELTA` for the exact rebuilt size and full verification.

## Input, output, and overwrite rules

- **Stdin (`-`):** `BASE` and `EARLIER...` must be files. Only `NEW` (`encode`, non-`--stream`), `DELTA` (`decode`, `info`), or `--list FILE` may be `-`.
- **Pipes:** any input may be a named pipe or a process substitution (`<(cmd)`), except `NEW` with `--stream`; it is read to its end, never mapped.
- **Stdout:** Omitting `-o` writes to non-TTY stdout (TTY exits `2`; `-o -` forces TTY output).
- **Atomic writes:** Regular outputs normally write to `.ndelta-PID-R.tmp` in the target directory, `R` 16 random hex digits as `mkstemp` makes them (following symlinks, preserving permissions), then rename after inputs close; temp files are removed on failure, panic, `SIGINT`, `SIGTERM`, or `SIGHUP`. If the target directory denies creating temp files and an allowed overwrite (`-f`, or `y` at the prompt) targets an existing writable file that is not an input, `encode`/`decode` (including `--list -f`) falls back to writing that file in place. Non-regular outputs (`/dev/null`, FIFOs) write in place.
- **Overwrites:** Without `-f`, an existing regular file (including a symlink target) prompts `[y/N]` on stderr if stdin and stderr are TTYs and no input is `-`; otherwise (and always for `--list` items) exits `1`. Without `-f`, an output that did not exist when the run began is renamed into place only if its name is still free: a file created there meanwhile is kept and the run exits `1`. Non-regular outputs overwrite without prompting.
- **Histories:** `EARLIER...` lists prior versions oldest first, interleaving files and `-d DELTA` (e.g. `v1.txt -d d2 v3.txt NEW`). The encoder considers every version given (within `--history-window` and `--history-bytes`), and a delta may name up to `--history-refs` earlier versions at any distance.

## JSON output

`--json` prints one JSON object to stdout (including errors) and disables ANSI color.

=== "encode"
    ```json
    {"output":"v2.nd","base_bytes":404,"new_bytes":414,"delta_bytes":16,"ratio":0.038647,"seconds":0.000737,"level":3}
    ```

    With a history, `base_bytes` is the byte length of the last earlier version (rebuilt if given as `-d DELTA`).

=== "decode"
    ```json
    {"output":"rebuilt.md","base_bytes":404,"delta_bytes":16,"new_bytes":414,"seconds":0.000150}
    ```

    `delta_bytes` is `null` for stdin (`-`) or pipe `DELTA`; with a history, `base_bytes` is the byte length of the last earlier version (rebuilt if given as `-d DELTA`, or `null` if an unreferenced `-d DELTA` could not be rebuilt).

=== "encode/decode --list"
    ```json
    {"items":1,"failed":[],"seconds":0.000379}
    ```

    `items` is total manifest items attempted (TSV/JSONL lines or JSON array elements); each `failed` entry is `{"line": <1-based line>, "error": "<message>"}` (plus `"item": <1-based index>` for JSON arrays).

=== "info"
    ```json
    {"delta_bytes":16,"rebuilds_bytes":414,"checked":false,"layers":["fast layout"],"features":[],"versions_needed":1}
    ```

    `delta_bytes` is always populated (including from stdin); `rebuilds_bytes` is `null` if `BASE` is omitted on a delta needing it, required earlier versions are omitted, or a required Cargo feature was left out of the build. `features` lists outer header [Cargo features](./cargo-features.md) (it does not inspect nested layers inside font, call-site, base64, or container deltas).

=== "errors"
    Runtime error (exit `1`; `--list` item failures return the batch object above):

    ```json
    {"error":"cannot read DELTA 'missing.nd': no such file"}
    ```

    Usage error (exit `2`):

    ```json
    {"error":"--json prints a summary on stdout: write the output to a file with -o PATH","usage":true}
    ```

## Environment variables

CLI options override environment variables; `ndelta` reads no configuration file.

| Variable | Values | Equivalent / behavior |
| --- | --- | --- |
| `NDELTA_COLOR` | `always`/`yes`/`force`, `never`/`no`/`none`, `auto`/`tty`/`if-tty` | Same as `--color`; invalid values print a stderr `note:` and are ignored. |
| `NDELTA_THREADS` | non-negative integer | Same as `--threads`; invalid values fail with exit `2`. |
| `NDELTA_LOG` | `debug`, `trace` | Same as `-vv` (stderr debug logs); other values ignored. |
| `NO_COLOR` | non-empty | Disables color under `auto`. |
| `CLICOLOR_FORCE` | non-empty | Forces color under `auto` if `NO_COLOR` is unset or empty. |
| `COLUMNS` | integer `>= 20` | Stderr wrap width (default: terminal width or `80`); invalid or `< 20` ignored. |

Color precedence: `--json` (off) > `--color` > `NDELTA_COLOR` > `NO_COLOR` > `CLICOLOR_FORCE` > TTY and `TERM != dumb`.

## Exit status

| Code | Meaning |
| --- | --- |
| `0` | Success (including closed stdout pipe). |
| `1` | Runtime failure: I/O, refused overwrite, corrupt/truncated/mismatched delta, `--max-output` or `--max-memory` exceeded, missing feature/history, or failed `--list` item. |
| `2` | Usage error: unknown command/flag, missing/no arguments, invalid value, or TTY binary output without `-o`. |

## Completions and man page

Writes shell completions or the `ndelta(1)` man page to stdout:

```bash
ndelta completions bash   # or zsh, fish
ndelta manpage
```
