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
  status: published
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

On small files, most of a single `ndelta` call goes into starting the process and setting up encoder or decoder tables. When you have dozens or thousands of files to patch, `--list` runs everything in one process across all CPU cores, reusing one `Encoder` or `Decoder` per worker thread.

## 1. Simple pairs with TSV

For plain base-to-new pairs, write a tab-separated manifest (`BASE<TAB>NEW<TAB>DELTA`). Both `encode --list` and `decode --list` read the exact same file format, so you do not need to rewrite manifests between creating patches and applying them.

Create three sample pairs and a manifest `batch/items.txt`:

```bash
mkdir -p batch
printf 'v1 chapter 1\n' > batch/ch1-v1.md; printf 'v2 chapter 1\n' > batch/ch1-v2.md
printf 'v1 chapter 2\n' > batch/ch2-v1.md; printf 'v2 chapter 2\n' > batch/ch2-v2.md
printf 'v1 chapter 3\n' > batch/ch3-v1.md; printf 'v2 chapter 3\n' > batch/ch3-v2.md

printf 'batch/ch1-v1.md\tbatch/ch1-v2.md\tbatch/ch1.nd\n' > batch/items.txt
printf 'batch/ch2-v1.md\tbatch/ch2-v2.md\tbatch/ch2.nd\n' >> batch/items.txt
printf 'batch/ch3-v1.md\tbatch/ch3-v2.md\tbatch/ch3.nd\n' >> batch/items.txt
```

Encode every row in one process (or pass `--list -` to read from stdin):

```bash
ndelta encode --list batch/items.txt
```

!!! output
    ![Terminal output: encoded 3 items](../assets/terminal/batch-encode-light.png){ .light-only }
    ![Terminal output: encoded 3 items](../assets/terminal/batch-encode-dark.png){ .dark-only }

Apply the deltas with the same manifest. On a target machine that only has the bases and `.nd` files, run `ndelta decode --list batch/items.txt`. Because `batch/ch*-v2.md` already exist in this local directory, pass `-f` to allow overwriting them:

```bash
ndelta decode -f --list batch/items.txt
```

!!! output
    ![Terminal output: decoded 3 items](../assets/terminal/batch-decode-light.png){ .light-only }
    ![Terminal output: decoded 3 items](../assets/terminal/batch-decode-dark.png){ .dark-only }

!!! warning "Overwrites in local round trips"
    Running `ndelta decode -f --list` against the same manifest replaces the `NEW` files in column 2 (or `"new"` in JSON). To keep originals untouched while testing locally, point column 2 to fresh output paths in a separate manifest.

## 2. Histories and chained items with JSON

When a batch includes multi-version histories, earlier `-d` deltas, or filenames containing tabs, use a JSON array or JSONL (one object per line, which can also be mixed with TSV lines). Add a third chapter-1 version and write `batch/manifest.json`:

```bash
printf 'v3 chapter 1\n' > batch/ch1-v3.md
cat <<'EOF' > batch/manifest.json
[
  {
    "base": "batch/ch1-v1.md",
    "new": "batch/ch1-v2.md",
    "delta": "batch/ch1.nd"
  },
  {
    "earlier": ["batch/ch1-v1.md", {"delta": "batch/ch1.nd"}],
    "new": "batch/ch1-v3.md",
    "delta": "batch/ch1-v3.nd"
  },
  {
    "base": "batch/ch2-v1.md",
    "new": "batch/ch2-v2.md",
    "delta": "batch/ch2.nd"
  }
]
EOF

ndelta encode -f --list batch/manifest.json
```

`ndelta` inspects every item's inputs and outputs before starting workers. Independent items run in parallel across all cores, while any item that reads an earlier item's output waits automatically for its producer to finish (for `encode --list` above, item 2 waits for `ch1.nd`; on `decode --list`, `ch1.nd` is already an input on disk):

```mermaid
flowchart LR
    A["encode item 1: ch1.nd"] --> B["encode item 2: ch1-v3.nd\n(waits for ch1.nd)"]
    C["encode item 3: ch2.nd\n(runs in parallel)"]
```

If a producer fails, its dependents are skipped rather than reading stale files. Every other item still runs, failures print to stderr (or collect under `failed` with `--json`), and the process exits `1` at the end.

Useful flags for production batches: `--threads N` to cap workers, `--json` for structured reporting, and `--max-output SIZE --max-memory SIZE` for untrusted inputs. See [Batch manifests](../reference/cli/batch-manifests.md) for full schema and path rules.

## 3. Reuse a `Decoder` or `Encoder` in Rust

In Rust, keep one `Decoder` (or `Encoder`) per thread and pass a reusable `Vec<u8>` to `decode_into` / `encode_into`. Model tables and scratch buffers stay warm across calls without reallocating:

```rust
use ndelta::{DecodeOptions, Decoder};

let items: Vec<(&[u8], &[u8])> = load_pairs();
let mut decoder = Decoder::new(); // (1)!
let mut out = Vec::new();
let opts = DecodeOptions::new().max_output(10 << 20).max_memory(Some(64 << 20));

for (base, delta) in items {
    decoder.decode_into(base, delta, opts, &mut out)?; // (2)!
    process(&out);
}
```

1. Keeps level 4-6 model tables and scratch allocations alive between items.
2. Replaces `out` while reusing its allocated capacity; clears `out` on error.

`Encoder::new()` and `encode_into` follow the same pattern. See [Encoder and Decoder](../reference/rust/functions.md#encoder-and-decoder).
