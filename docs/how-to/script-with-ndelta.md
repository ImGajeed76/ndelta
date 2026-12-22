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
  status: draft
  aliases:
    - ndelta scripting
    - ndelta pipes
    - ndelta json
    - ndelta ci
  prev: ./trim-binary-size.md
  next: ./build-dist-binary.md
---

# Use ndelta in scripts and pipelines

Examples below use `handbook-v1.md`, `handbook-v2.md`, and `v2.nd` from [Quickstart](../quickstart.md).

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

## Overwrite files non-interactively

Outside a terminal, `encode` and `decode` refuse overwrites (exit `1`); pass `-f` (`--force`):

```bash
ndelta encode -f handbook-v1.md handbook-v2.md -o v2.nd
```

Regular file outputs normally write to a same-directory temp file and rename on completion, leaving no partial files (if the target directory denies creating temp files and an allowed overwrite—`-f`, or `y` at the prompt—targets an existing writable file that is not an input, `ndelta` falls back to writing in place).

## Pipe through stdin and stdout

`BASE` must be a file; `NEW` (`encode`) and `DELTA` (`decode`, `info`) accept `-` for stdin. Omit `-o` (or pass `-o -`) to write to piped or redirected stdout:

```bash
ndelta encode handbook-v1.md - < handbook-v2.md \
  | ndelta decode handbook-v1.md - \
  > rebuilt.md
```

## Parse `--json` output

`--json` on `encode`, `decode`, or `info` prints one JSON object on stdout—including errors, instead of stderr. Single-file `encode` and `decode` require `-o PATH` pointing to a file (`--list --json` prints `items` and `failed` without `-o`):

```bash
ndelta encode --json -f handbook-v1.md handbook-v2.md -o v2.nd
```

!!! output
    ```json
    {"output":"v2.nd","base_bytes":404,"new_bytes":414,"delta_bytes":16,"ratio":0.038647,"seconds":0.000516,"level":3}
    ```

```bash
ndelta info --json handbook-v1.md v2.nd
```

!!! output
    ```json
    {"delta_bytes":16,"rebuilds_bytes":414,"checked":false,"layers":["fast layout"],"features":[],"versions_needed":1}
    ```

Errors print `{"error":"..."}` (exit `1`) or `{"error":"...","usage":true}` (exit `2`). See [CLI reference](../reference/cli.md#json-output) for all fields.

## Control logs, threads, and exit codes

When stderr is not a terminal, `ndelta` disables color, omits the summary, and prints plain `ndelta: ...` error lines.

- `-v` logs the summary; `-q` silences notes (such as ignored flags); `-vv` (`NDELTA_LOG=debug`) logs debug traces.
- `NDELTA_THREADS` caps threads (`--threads` wins); `NDELTA_COLOR=never` or `NO_COLOR=1` disables color even on TTYs (`--color` wins). No config file is read.
- Exit codes: `0` done (or closed stdout pipe), `1` runtime failure, `2` usage error. A closed stdout pipe exits `0` deliberately; under `set -o pipefail`, a failing downstream command still fails the pipeline.

See also: [Batch encode and decode in one process](./batch-decode.md).
