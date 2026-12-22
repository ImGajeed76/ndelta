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
  status: draft
  aliases:
    - stream large files
    - encode_stream
    - decode_stream
    - bounded memory
  prev: ./batch-decode.md
  next: ./trim-binary-size.md
---

# Stream large files with bounded memory

Stream large files window by window instead of holding `NEW` in RAM (defaults: 8 MiB segments, 2 GiB base window; files under 16 MiB encode in memory—all tunable in [Limits](../reference/limits.md)).

=== "CLI"
    On 64-bit Unix and Windows, the CLI memory-maps large regular `BASE` files automatically (small files, pipes, and 32-bit targets are read into memory). Generate a ~17.9 MiB log pair (above the 16 MiB default streaming threshold) and encode with `--stream`:

    ```bash
    seq -f '2026-11-01T12:00:00Z INFO request=%07g status=200 latency_ms=14' 1 280000 \
      > events-v1.log
    sed '140000s/status=200 latency_ms=14/status=503 latency_ms=912/' \
      events-v1.log > events-v2.log

    ndelta encode --stream events-v1.log events-v2.log -o events-stream.nd
    ```

    !!! output
        ![Terminal output: wrote events-stream.nd: 35 B (0.00019% of 17.9 MiB)](../assets/terminal/stream-encode.png)

    `ndelta decode` streams by default:

    ```bash
    ndelta decode events-v1.log events-stream.nd -o events-rebuilt.log
    cmp events-v2.log events-rebuilt.log && echo "identical"
    ```

    !!! output
        ![Terminal output: wrote events-rebuilt.log: 17.9 MiB from 35 B delta, followed by identical from cmp](../assets/terminal/stream-decode.png)

    See [`--stream` in the CLI reference](../reference/cli.md#ndelta-encode) for constraints (file-only `NEW`, single `BASE`, disabled layers) and [Limits](../reference/limits.md) to tune segment and window sizes.

=== "Rust"
    Requires the default `std` feature. Pass `base` as `&[u8]` (memory-map it if it exceeds RAM):

    ```rust
    use std::fs::File;
    use std::io::{BufReader, BufWriter, Write};
    use ndelta::{DecodeOptions, Options};

    let base = std::fs::read("events-v1.log")?;
    let new_file = File::open("events-v2.log")?;
    let new_len = new_file.metadata()?.len(); // (1)!

    let mut delta = BufWriter::new(File::create("events-stream.nd")?);
    ndelta::encode_stream(&base, BufReader::new(new_file), new_len, &mut delta, Options::level(3))?; // (2)!
    delta.flush()?;

    let delta_in = BufReader::new(File::open("events-stream.nd")?);
    let mut rebuilt = BufWriter::new(File::create("events-rebuilt.log")?);
    ndelta::decode_stream(&base, delta_in, &mut rebuilt, DecodeOptions::new())?; // (3)!
    rebuilt.flush()?;
    ```

    1. `encode_stream` requires the exact byte length of `new` up front (`UnexpectedEof` if the reader ends early).
    2. Streams `new` in 8 MiB segments (default) without loading it into RAM; files shorter than 16 MiB encode in memory automatically.
    3. Interoperates with in-memory `encode` and `decode`; use `decode_stream_mut` to avoid copying `base` for filtered deltas.

    - Interoperates with in-memory `encode` and `decode`.
    - See [Rust API reference](../reference/rust-api.md#streaming-functions-std-feature) for `decode_stream_mut` and errors, and [Limits](../reference/limits.md) for `stream_segment_log`, `stream_window`, and `DecodeOptions::stream_ahead`.
