---
title: Decode untrusted deltas safely
description: Protect ndelta decoders against oversized outputs, wrong bases, damaged patches, and slow recompression layers.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/untrusted-deltas
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - untrusted deltas
    - max-output
    - delta security
    - integrity check
  prev: ./choose-a-level.md
  next: ./batch-decode.md
---

# Decode untrusted deltas safely

A few bytes of delta can describe gigabytes of output, or of data the decoder expands and compresses again. Cap output size and memory, verify integrity, and bound CPU time. Examples below use `handbook-v1.md`, `handbook-v2.md`, and `v2.nd` from [Quickstart](../quickstart.md).

??? note "Create handbook-v1.md, handbook-v2.md, and v2.nd"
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

    ndelta encode handbook-v1.md handbook-v2.md -o v2.nd
    ```

## 1. Cap output size and memory

By default, both output size and the decoder's memory are unlimited. For untrusted deltas, set **both**:

- `--max-output` / `DecodeOptions::max_output`: refuses deltas whose rebuilt output exceeds the limit before decoding (`Error::TooLarge`, exit `1`).
- `--max-memory` / `DecodeOptions::max_memory`: refuses deltas that need more than this much **extra memory** (expanded archives, `xz`/`zstd` recompression tables, rewritten base copies, and rebuilt history versions) before allocating it (`Error::TooLarge`, exit `1`). Total process memory is roughly this limit plus:
  - **8 MiB per thread** (or **64 MiB per thread** when decoding `-6` context-mixing deltas),
  - **the rebuilt output** (`--max-output`), and
  - **about 3× what archives inside your `BASE` expand to** plus per-byte layer tables.

  See [`DecodeOptions::max_memory`](../reference/rust/options.md#peak-heap-accounting) for the exact peak-heap formula and worst-case terms.

=== "CLI"
    ```bash
    ndelta decode --max-output 200 --max-memory 4M \
      handbook-v1.md v2.nd -o rebuilt-small.md
    ```

    !!! output "Expected error" { type=warning }
        ![Terminal error output: 'v2.nd' rebuilds 414 B, exceeding --max-output 200 B](../assets/terminal/untrusted-max-output-light.png){ .light-only }
        ![Terminal error output: 'v2.nd' rebuilds 414 B, exceeding --max-output 200 B](../assets/terminal/untrusted-max-output-dark.png){ .dark-only }

    Suffixes `K`, `M`, `G`, `T` mean KiB, MiB, GiB, TiB (e.g. `10M`).

=== "Rust"
    ```rust
    use ndelta::{DecodeOptions, Error};

    let opts = DecodeOptions::new()
        .max_output(10 << 20)        // (1)!
        .max_memory(Some(64 << 20)); // (2)!
    match ndelta::decode_with(&base, &delta, opts) {
        Ok(new) => { /* use new */ }
        Err(Error::TooLarge) => { /* reject oversized delta */ } // (3)!
        Err(e) => return Err(e),
    }
    ```

    1. Refuses deltas rebuilding more than 10 MiB before allocating output.
    2. Caps extra decode memory (expanded archives, recompression tables, rewritten base copies, history versions) to 64 MiB.
    3. Returned when either `max_output` or `max_memory` is exceeded.

## 2. Verify authenticity and integrity

Against hostile senders, verify a cryptographic signature with a **trusted key**, or compare the delta's (or rebuilt file's) SHA-256 against an **expected digest obtained from a trusted channel**, never a digest supplied alongside the patch by the same untrusted sender.

When you control encoding and want to catch accidental corruption or a wrong base, add `--check` or `Options::default().check(true)`. This adds a 4-byte non-cryptographic checksum (XXH64's low 32 bits, 5 bytes on the wire including its 1-byte wrapper tag), verified automatically on decode (failing with `Error::Mismatch`, or earlier with `Error::Corrupt` or `Error::Truncated` if the wrong base breaks decoding before the checksum is reached).

Here we encode a checked delta, intentionally corrupt its last byte, and try to decode it:

```bash
ndelta encode --check handbook-v1.md handbook-v2.md -o v2-checked.nd
printf '\x00' | dd of=v2-checked.nd bs=1 seek=20 count=1 conv=notrunc 2>/dev/null # (1)!
ndelta decode handbook-v1.md v2-checked.nd -o bad.md
```

1. Overwrites the final byte of the 21-byte checked delta to simulate bit rot or tampering in transit (decoding against the wrong base fails with `Error::Mismatch` or earlier with `Error::Corrupt` / `Error::Truncated`).

!!! output "Expected error" { type=warning }
    ![Terminal output encoding v2-checked.nd (21 B), corrupting its last byte, and failing the integrity check on decode](../assets/terminal/untrusted-check-light.png){ .light-only }
    ![Terminal output encoding v2-checked.nd (21 B), corrupting its last byte, and failing the integrity check on decode](../assets/terminal/untrusted-check-dark.png){ .dark-only }

With `-o`, `ndelta` normally writes a temporary file beside the target and renames it only on success, leaving the target untouched on failure. If the target directory denies creating temporary files and an allowed overwrite (`-f`, or `y` at the prompt) targets an existing writable file that is not an input, the CLI falls back to writing in place. For untrusted inputs, always decode to a fresh path in a writable staging directory and move it into place only after exit `0`. On stdout, unverified bytes stream before the check finishes; discard them if `ndelta` exits `1`.

## 3. Bound CPU time

!!! warning
    `--max-output` and `--max-memory` bound bytes, not CPU time. Deltas that expand archives make the decoder recompress `xz` or high-level `zstd` at a few MB/s, which can busy a worker for minutes at large limits.

- Keep `--max-output` and `--max-memory` as small as possible.
- Limit parallelism with `--threads 1` or `DecodeOptions::new().threads(1)`. `ndelta` has no built-in timeout; run untrusted decodes in a subprocess with an external timeout if you need hard cancellation.
- In Rust, omit the `containers`, `xz`, and `zstd` features unless you need archive expansion ([Build a smaller decoder](./trim-binary-size.md)).
