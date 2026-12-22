---
title: How ndelta works
description: Architectural overview of ndelta's cursor-relative copies, fast tANS and adaptive range coders, binary and archive layers, streaming windows, and reproducibility.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/explanation/how-ndelta-works
  type: explanation
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: draft
  aliases:
    - how ndelta works
    - ndelta architecture
    - cursor relative copies
    - approximate copies
  prev: ../how-to/build-dist-binary.md
  next: ./benchmarks.md
---

# How ndelta works

`ndelta` pairs one copy-and-literal core with specialized layers for archives, executables, structured formats, and multi-version histories. Layers wrap in order (including format filters on entries inside `.apk`/`.jar`):

```mermaid
flowchart LR
    A["Archive expansion\ngzip, zip, PNG, PDF, xz, zstd"] --> B["Format filters\nARM64, PE, DEX/class, fonts, base64"]
    B --> C["Copy/literal parse\nhash, DP, suffix arrays"]
    C --> D["Entropy coding\nraw, tANS, range, CM"]
```

## Cursor-relative copies

The decoder tracks a base-file cursor at the previous copy's end, so resuming from it costs only a few bits. Copies can also target:

- saved cursors;
- a *diagonal* cursor past a same-length replacement;
- a signed cursor offset;
- an earlier offset in already-decoded output.

Under the *anchor* rule, short borrowed phrases leave the cursor intact to preserve alignment. Single-hunk edits bypass the coder as a compact bit-packed splice (header bits plus raw inserted bytes); incompressible data also falls back to a splice, capping delta overhead at a few bytes.

## One format, three speed tiers

Levels 0–6 share one format family trading encode cost, decode speed, and size ([Choose a compression level](../how-to/choose-a-level.md)):

- **Raw operations (level 0):** Writes level 1's parse as raw literals and varint copies, decoding near `memcpy` speed without entropy tables.
- **Fast tANS (levels 1–3):** Codes each operation as three symbols (literal run, copy source, length) plus raw bits using static trained or compact fitted tANS tables—one lookup per symbol on decode. A segment falls back to the adaptive range coder when that is clearly smaller.
- **Adaptive binary range coding (levels 4–6, and fallback from levels 1–3):** Updates bit probabilities per decision from trained priors, avoiding warmup overhead on small patches. Literals use a base-seeded order-1 context model steered after copies by the byte the copy would have continued with (matched-literal coding); literal-heavy deltas can split literals into an interleaved rANS block stream for faster decode.

Level 1 parses greedily; levels 2–6 combine hash buckets, dynamic programming over live model prices, and suffix arrays (at levels 4–6 for all files, and at levels 2–3 for text), skipping unchanged stretches as one copy.

## Binaries and renumbered tables

Recompilation shifts addresses, turning identical functions into near-matches with scattered byte diffs. Like `bsdiff`, `ndelta` encodes an *approximate copy* plus byte differences, but codes them with a context model—not a generic compressor—predicting changes from surrounding old bytes, strides, address carries, recent 32-bit word deltas, and *target shifts* (relative-call displacements reflecting caller and callee movement). Linux and macOS x86-64 executables rely on this approximate-copy model, plus the call-site table layer from level 3.

Format filters rewrite structured layouts before diffing:

- **ARM64 (ELF/Mach-O):** Rewrites branch and `ADRP` fields as target references (plus absolute-branch BCJ transforms at levels 5–6).
- **Windows x86-64 (PE):** Rewrites `.pdata` exception tables as gaps and lengths so moved functions match.
- **Android DEX and Java `.class` (including inside `.apk`/`.jar`):** Matches renumbered string, type, field, and method tables by content, sends index shifts, and remaps base references.
- **Fonts and base64:** Splits TrueType `glyf`/`loca` outlines by field (WOFF2-style) and decodes long base64 runs.

## Lossless archive expansion

Any edit inside a `.tar.gz`, `.zip`, `.jar`, `.apk`, `.docx`, `.png`, `.pdf`, `.tar.xz`, or `.pkg.tar.zst` scrambles subsequent compressed bytes. `ndelta` inflates matching streams, diffs the uncompressed data, and records exact recompression recipes using three internal workspace crates:

- **Deflate (`ndelta-deflate`):** Recognizes common encoders (zlib, `gzip`, Chromium/Node.js zlib) in two bytes; for other deflate streams, stores minimal corrections against a zlib-like token prediction. When settings match, decoding reuses base deflate tokens on unchanged spans and recompresses only around edits.
- **xz (`ndelta-xz`) and zstd (`ndelta-zstd`):** Recovers exact encoder parameters and rebuilds changed frames byte for byte—pipe-written zstd frames (such as `makepkg`, `tar --zstd`, or `zstd < file`) at levels 3–4 from level 2, and recognized `.xz` streams plus pipe-written zstd levels 16–21 at level 6 (or when explicitly enabled)—paying full recompression cost on decode.

Level 1 leaves archives compressed; level 2 keeps an expanded stream only when a fitted decode-time model predicts savings outweigh recompression time; levels 3–6 keep any expanded stream that makes the delta smaller (archive expansion is not governed by `--max-slowdown`).

## Streaming, histories, and reproducibility

Large inputs split into independent windows for parallel decode. In streaming mode (which skips whole-file executable filters and container layers above two segments, 16 MiB by default, while still expanding changed zip entries up to `archive-max-plain`), `NEW` streams in 8 MiB segments while bases over 2 GiB are indexed one 2 GiB window at a time (all tunable via [Limits](../reference/limits.md)); memory-mapping `BASE` keeps RAM bounded to the index and active segments rather than the whole base.

Multi-version histories sample content-defined fingerprints across every earlier version given (within overridable count and byte limits) and may name earlier versions at any distance (up to a configurable reference limit) for reverts and merges; decoding rebuilds only the versions a delta actually references and drops them once no later step needs them.

Every delta is reproducible: identical inputs, level, and options yield byte-identical output across 64-bit, 32-bit, `wasm32`, `no_std`, and any thread count because large inputs always partition into a fixed 8-job layout executed in parallel or sequentially.

Next: [Benchmarks and comparisons](./benchmarks.md) or [Delta format](../reference/format.md).
