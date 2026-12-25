---
title: Use ndelta in scripts and pipelines
description: Run ndelta non-interactively with -f overwrites, stdin/stdout pipes, --json output, NDELTA_* environment variables, and exit codes.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/script-with-ndelta
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - ndelta scripting
    - ndelta pipes
    - ndelta json
    - ndelta ci
  prev: ./trim-binary-size.md
  next: ./build-dist-binary.md
---

# Use ndelta in scripts and pipelines

`ndelta` behaves predictably in CI jobs, build scripts, and shell pipelines: when stdin or stderr is not a terminal, it never waits on an interactive prompt, disables ANSI color by default, and never reads hidden config files. Pass `-f` whenever a script intends to overwrite an existing file unattended.

The examples below use `handbook-v1.md` and `handbook-v2.md` from [Quickstart](../quickstart.md).

??? note "Create handbook-v1.md and handbook-v2.md"
    ```bash
    cat <<'EOF' > handbook-v1.md
    # Operations Handbook

    ## Deploy checklist

    1. Run the test suite on the release branch.
    2. Tag the release as `v1.4.0`.
    3. Build the release binary and upload checksums.
    4. Notify `#ops` before rolling out to eu-west.
    5. Watch error rates for 15 minutes after rollout.

    ## On-call rotation

    Primary: Maya Chen (maya@example.com)
    Secondary: Jonas Weber (jonas@example.com)
    Escalation window: 15 minutes.
    EOF

    cat <<'EOF' > handbook-v2.md
    # Operations Handbook

    ## Deploy checklist

    1. Run the test suite on the release branch.
    2. Tag the release as `v1.5.0`.
    3. Build the release binary, sign it, and upload checksums.
    4. Notify `#ops` before rolling out to eu-west.
    5. Watch error rates for 15 minutes after rollout.

    ## On-call rotation

    Primary: Maya Chen (maya@example.com)
    Secondary: Jonas Weber (jonas@example.com)
    Escalation window: 10 minutes.
    EOF
    ```

## 1. Overwrite outputs safely with `-f`

In an interactive terminal (when both stdin and stderr are TTYs and no input is `-`), `ndelta` asks before replacing an existing file. Otherwise it refuses immediately with exit code `1` so non-interactive scripts never hang waiting for input.

Pass `-f` (`--force`) when your script intends to replace an existing target:

```bash
ndelta encode -f handbook-v1.md handbook-v2.md -o v2.nd
```

By default, `ndelta` writes to a temporary file in the same directory and renames it into place once complete. If encoding or decoding fails partway through, the previous file stays intact and no half-written output is left behind.

!!! note "Read-only directory fallback"
    If the target directory denies creating temporary files and an allowed overwrite (`-f`, or `y` at an interactive prompt) targets an existing writable file that is not also an input, `ndelta` falls back to writing directly in place. For untrusted inputs or strict atomicity, write to a fresh path inside a writable staging directory and move it after a `0` exit.

## 2. Stream through stdin and stdout

`BASE` cannot be `-` (stdin), though regular files, named pipes, and process substitutions (`<(cmd)`) all work. Both `NEW` (on `encode`, without `--stream`) and `DELTA` (on `decode` and `info`) accept `-` to read from stdin.

When stdout is piped or redirected, you can omit `-o` (or pass `-o -`) to stream the output directly. `ndelta` refuses to dump raw binary output to an interactive terminal.

```bash
set -o pipefail
ndelta encode handbook-v1.md - < handbook-v2.md |
  ndelta decode handbook-v1.md - > rebuilt.md
```

The first command reads `NEW` from stdin (`-`) and writes the delta to the pipe because `-o` is omitted. The second reads that delta from stdin (`-`), rebuilds it against `handbook-v1.md`, and redirects the decoded bytes to `rebuilt.md`. `set -o pipefail` ensures a failure in `encode` fails the whole pipeline.

## 3. Parse structured output with `--json`

Pass `--json` to `encode`, `decode`, or `info` to get one compact JSON object on stdout (the examples below are pretty-printed for readability). Errors are also printed as JSON on stdout instead of plain text on stderr, so a caller only needs to parse one stream.

For single-file `encode` and `decode`, `--json` requires `-o PATH` pointing to a real file so the JSON report never collides with raw binary bytes on stdout (`--list --json` prints `items` and `failed` without `-o`).

```bash
ndelta encode --json -f handbook-v1.md handbook-v2.md -o v2.nd
```

!!! output
    ```json
    {
      "output": "v2.nd",
      "base_bytes": 404,
      "new_bytes": 414,
      "delta_bytes": 16,
      "ratio": 0.038647,
      "seconds": 0.000516,
      "level": 3
    }
    ```

Because stdout is a single JSON object, tools like `jq` can pull fields directly into shell variables or CI logs:

```bash
stats=$(ndelta encode --json -f handbook-v1.md handbook-v2.md -o v2.nd)
printf 'delta=%s bytes (ratio=%s)\n' \
  "$(jq -r '.delta_bytes' <<< "$stats")" \
  "$(jq -r '.ratio' <<< "$stats")"
```

`ndelta info --json` reports header metadata the same way. Passing `BASE` fills in `rebuilds_bytes` when the base length is needed; omitting `BASE` inspects the delta file alone:

```bash
ndelta info --json handbook-v1.md v2.nd
```

!!! output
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

When a `--json` command fails, it writes one error object to stdout before exiting. Runtime errors exit `1`:

```json
{"error":"'v2.nd' already exists (pass -f to overwrite)"}
```

Usage errors exit `2` and include `"usage":true`:

```json
{"error":"unknown option --bad","usage":true}
```

See [JSON, environment, and exit codes](../reference/cli/json-and-env.md#json-output) for the full list of fields across `encode`, `decode`, `info`, and `--list`.

## 4. Control verbosity and environment variables

When stderr is not a terminal, `ndelta` keeps logs quiet and easy to parse: ANSI color is turned off, the `wrote ...` summary line is suppressed, and errors use a plain `ndelta: ...` prefix.

Use verbosity flags when you want more or less output in CI logs:

| Flag / variable | Effect |
|---|---|
| `-v` | Print the `wrote ...` summary line even when stderr is redirected |
| `-q` | Suppress the summary line, progress bar, and non-fatal notes (such as ignored flags) |
| `-vv` or `NDELTA_LOG=debug` / `trace` | Print debug traces (active limits, temp-file paths, layer choices) |

Two environment variables let you set defaults across a build environment without editing every command. Command-line flags always take precedence, and `ndelta` never reads a config file:

| Variable | Effect | Overridden by |
|---|---|---|
| `NDELTA_THREADS` | Cap worker threads for parallel stages and `--list` | `--threads N` |
| `NDELTA_COLOR=never` or `NO_COLOR=1` | Disable ANSI color even on interactive terminals | `--color auto\|always\|never` |

## 5. Check exit codes in shell scripts

`ndelta` uses three exit codes so scripts can distinguish bad invocations from runtime failures:

| Exit code | Meaning |
|---|---|
| `0` | Success (or stdout was closed early by a downstream pipe reader) |
| `1` | Runtime error (missing file, refused overwrite, corrupt delta, or limit exceeded) |
| `2` | Usage error (unknown flag, missing argument, or invalid option combination) |

When stdout is a pipe and the downstream command closes early (for example, `ndelta decode base.bin patch.nd | head -c 64`), `ndelta` exits `0` rather than failing with `SIGPIPE`. Under `set -o pipefail`, a downstream command that actually fails with a non-zero exit code still fails the pipeline as expected.

If you are encoding or decoding many files in a loop, switch to [Batch encode and decode in one process](./batch-decode.md) to avoid process-startup overhead and run independent items in parallel.
