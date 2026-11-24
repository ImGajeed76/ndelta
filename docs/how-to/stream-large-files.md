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
    The CLI memory-maps `BASE` automatically. Encode with `--stream`:

    ```bash
    ndelta encode --stream hb-v1/runbooks.md hb-v2/runbooks.md -o runbooks-stream.nd
    ```

    !!! output
        ```text
        wrote runbooks-stream.nd: 19,342 -> 166 bytes (0.86% of new) in 1.3 ms
        ```

    `ndelta decode` streams by default:

    ```bash
    ndelta decode hb-v1/runbooks.md runbooks-stream.nd -o runbooks-stream-out.md
    ```

    !!! output
        ```text
        wrote runbooks-stream-out.md: 19,342 bytes from a 166-byte delta in 0.4 ms
        ```

    See [`--stream` in the CLI reference](../reference/cli.md#ndelta-encode) for constraints (file-only `NEW`, single `BASE`, disabled layers) and [Limits](../reference/limits.md) to tune segment and window sizes.

=== "Rust"
    Requires the default `std` feature. Pass `base` as `&[u8]` (memory-map it if it exceeds RAM):

    ```rust
    use std::fs::File;
    use std::io::{BufReader, BufWriter, Write};
    use ndelta::{DecodeOptions, Options};

    let base = std::fs::read("hb-v1/runbooks.md")?;
    let new_file = File::open("hb-v2/runbooks.md")?;
    let new_len = new_file.metadata()?.len();

    let mut delta = BufWriter::new(File::create("runbooks-stream.nd")?);
    ndelta::encode_stream(&base, BufReader::new(new_file), new_len, &mut delta, Options::level(3))?;
    delta.flush()?;

    let delta_in = BufReader::new(File::open("runbooks-stream.nd")?);
    let mut rebuilt = BufWriter::new(File::create("runbooks-stream-out.md")?);
    ndelta::decode_stream(&base, delta_in, &mut rebuilt, DecodeOptions::new())?;
    rebuilt.flush()?;
    ```

    - Interoperates with in-memory `encode` and `decode`.
    - See [Rust API reference](../reference/rust-api.md#streaming-functions-std-feature) for `decode_stream_mut` and errors, and [Limits](../reference/limits.md) for `stream_segment_log`, `stream_window`, and `DecodeOptions::stream_ahead`.
