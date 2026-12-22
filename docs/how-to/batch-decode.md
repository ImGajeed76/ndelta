---
title: Batch encode and decode in one process
description: Encode or decode batches of deltas without per-file startup overhead using ndelta encode/decode --list on the CLI or a reused Encoder/Decoder in Rust.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/batch-decode
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: draft
  aliases:
    - batch decode
    - batch encode
    - decode list
    - encode list
    - reuse decoder
    - decode_into
  prev: ./untrusted-deltas.md
  next: ./stream-large-files.md
---

# Batch encode and decode in one process

Skip per-file startup and table setup: batch files in one CLI run or reuse a `Decoder` in Rust.

=== "CLI"
    Create sample files and a tab-separated manifest `batch/items.txt` (`BASE<TAB>NEW<TAB>DELTA`) for simple pairs:

    ```bash
    mkdir -p batch
    printf 'v1 chapter 1\n' > batch/ch1-v1.md; printf 'v2 chapter 1\n' > batch/ch1-v2.md
    printf 'v1 chapter 2\n' > batch/ch2-v1.md; printf 'v2 chapter 2\n' > batch/ch2-v2.md
    printf 'v1 chapter 3\n' > batch/ch3-v1.md; printf 'v2 chapter 3\n' > batch/ch3-v2.md

    printf 'batch/ch1-v1.md\tbatch/ch1-v2.md\tbatch/ch1.nd\n' > batch/items.txt
    printf 'batch/ch2-v1.md\tbatch/ch2-v2.md\tbatch/ch2.nd\n' >> batch/items.txt
    printf 'batch/ch3-v1.md\tbatch/ch3-v2.md\tbatch/ch3.nd\n' >> batch/items.txt
    ```

    Or use JSONL / a JSON array for multi-version histories, earlier `-d` deltas, or mixed batches:

    ```json title="batch/manifest.jsonl"
    {"base": "batch/ch1-v1.md", "new": "batch/ch1-v2.md", "delta": "batch/ch1.nd"}
    {"earlier": ["batch/ch1-v1.md", {"delta": "batch/ch1.nd"}], "new": "batch/ch1-v3.md", "delta": "batch/ch1-v3.nd"}
    ```

    Encode all items in one process across all cores (or pass `--list -` to read the manifest from stdin):

    ```bash
    ndelta encode --list batch/items.txt
    ```

    !!! output
        ![Terminal output: encoded 3 items](../assets/terminal/batch-encode.png)

    Decode using the exact same manifest. On a machine that only has the bases and deltas, omit `-f`; if the `NEW` files already exist (as in this local round trip), `-f` overwrites them in place:

    ```bash
    ndelta decode -f --list batch/items.txt
    ```

    !!! output
        ![Terminal output: decoded 3 items](../assets/terminal/batch-decode.png)

    !!! warning
        Running `ndelta decode -f --list` on the same manifest overwrites the `NEW` paths listed in column 2 (or `"new"`). To keep originals untouched when verifying locally, point column 2 to fresh output paths in a separate manifest.

    ```mermaid
    flowchart LR
        A["item 1: ch1.nd"] --> B["item 2: ch1-v3.nd\n(waits for ch1.nd)"]
        C["item 3: ch2.nd\n(runs in parallel)"]
    ```

    - Refuses to overwrite existing outputs unless `-f` / `--force` is passed.
    - Independent items run in parallel; chained items where a later entry reads an earlier entry's output wait automatically.
    - All valid items run; failures skip writing that item's output, print to stderr, and exit `1` at the end.

    Use `--threads N` to cap workers, `--json` for structured output, or `--max-output SIZE --max-memory SIZE` for untrusted inputs; see [CLI reference](../reference/cli.md#batch-list-format) for manifest rules and option details.

=== "Rust"
    Keep one `Decoder` per thread and reuse a `Vec<u8>` with `decode_into`:

    ```rust
    use ndelta::{DecodeOptions, Decoder};

    let items: Vec<(&[u8], &[u8])> = load_pairs();
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    let opts = DecodeOptions::new().max_output(10 << 20).max_memory(Some(64 << 20));

    for (base, delta) in items {
        decoder.decode_into(base, delta, opts, &mut out)?;
        process(&out);
    }
    ```

    `Encoder::new()` and `encode_into` work the same way; see [Rust API reference](../reference/rust-api.md#encoder-and-decoder).
