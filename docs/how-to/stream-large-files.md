---
title: Stream large files with bounded memory
description: Encode and decode large files without loading NEW into RAM, using --stream or encode_stream/decode_stream.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/stream-large-files
  type: how-to
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - stream large files
    - encode_stream
    - decode_stream
    - bounded memory
  prev: ./batch-decode.md
  next: ./trim-binary-size.md
---

# Stream large files with bounded memory

By default, `ndelta encode` reads `NEW` into memory and builds a full match index over `BASE` (the CLI memory-maps large regular `BASE` files on 64-bit platforms, while small files, pipes, and 32-bit targets are read into RAM). That is fast for megabyte-sized files, but multi-gigabyte disk images, database dumps, or log archives can quickly exhaust memory.

Streaming mode reads `NEW` in **8 MiB segments** and indexes bases larger than **2 GiB** one window at a time, keeping memory bounded while still finding matches across the base. Any file shorter than two segments (**16 MiB** by default) automatically encodes in memory instead, so `--stream` is safe to turn on for mixed workloads.

## 1. Stream from the CLI

Generate a ~17.9 MiB log pair (above the 16 MiB streaming threshold) and encode it with `--stream`:

```bash
seq -f '2026-11-01T12:00:00Z INFO request=%07g status=200 latency_ms=14' \
  1 280000 > events-v1.log
sed '140000s/status=200 latency_ms=14/status=503 latency_ms=912/' \
  events-v1.log > events-v2.log

ndelta encode --stream events-v1.log events-v2.log -o events-stream.nd
```

!!! output
    ![Terminal output: wrote events-stream.nd: 35 B (0.00019% of 17.9 MiB)](../assets/terminal/stream-encode-light.png){ .light-only }
    ![Terminal output: wrote events-stream.nd: 35 B (0.00019% of 17.9 MiB)](../assets/terminal/stream-encode-dark.png){ .dark-only }

`ndelta decode` already streams by default, so decoding needs no extra flag:

```bash
ndelta decode events-v1.log events-stream.nd -o events-rebuilt.log
cmp events-v2.log events-rebuilt.log && echo "identical"
```

!!! output
    ![Terminal output: wrote events-rebuilt.log: 17.9 MiB from 35 B delta, followed by identical from cmp](../assets/terminal/stream-decode-light.png){ .light-only }
    ![Terminal output: wrote events-rebuilt.log: 17.9 MiB from 35 B delta, followed by identical from cmp](../assets/terminal/stream-decode-dark.png){ .dark-only }

## 2. Stream from Rust

Requires the default `std` feature. Pass `base` as `&[u8]` (memory-map it if it exceeds RAM) and stream `new` and `delta` through standard `Read` / `Write` handles:

```rust
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use ndelta::{DecodeOptions, Options};

let base = std::fs::read("events-v1.log")?;
let new_file = File::open("events-v2.log")?;
let new_len = new_file.metadata()?.len(); // (1)!

let mut delta = BufWriter::new(File::create("events-stream.nd")?);
ndelta::encode_stream( // (2)!
    &base,
    BufReader::new(new_file),
    new_len,
    &mut delta,
    Options::level(3),
)?;
delta.flush()?;

let delta_in = BufReader::new(File::open("events-stream.nd")?);
let mut rebuilt = BufWriter::new(File::create("events-rebuilt.log")?);
ndelta::decode_stream(&base, delta_in, &mut rebuilt, DecodeOptions::new())?; // (3)!
rebuilt.flush()?;
```

1. `encode_stream` requires the exact byte length of `new` up front (`UnexpectedEof` if the reader ends early).
2. Streams `new` in 8 MiB segments (default) without loading it into RAM; files shorter than 16 MiB encode in memory automatically.
3. Interoperates with in-memory `encode` and `decode`; use `decode_stream_mut` to avoid copying `base` for filtered deltas.

## Trade-offs to keep in mind

- **Regular file `NEW`, single `BASE`:** `--stream` needs the exact length of `NEW` up front, so `NEW` cannot be stdin (`-`) or a pipe, and multi-version histories are not supported in streaming mode.
- **Whole-file layers skipped above 16 MiB:** Once streaming kicks in, whole-file executable filters and non-zip container layers are skipped (changed zip entries up to `archive-max-plain` still expand from `-2`). Deltas on huge executables or `.tar.gz` archives can therefore be larger than in-memory encodes.
- **Tunable defaults:** Segment size (`stream-segment-log`, default 8 MiB), base window (`stream-window`, default 2 GiB), and Rust decode read-ahead (`DecodeOptions::stream_ahead`, default 64 MiB) are all configurable in [Limits](../reference/limits.md). See also [Streaming functions](../reference/rust/functions.md#streaming-std-feature).
