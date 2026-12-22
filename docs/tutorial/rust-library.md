---
title: Embed ndelta in a Rust program
description: Build a small Rust tool that encodes, verifies, and decodes deltas with ndelta.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/tutorial/rust-library
  type: tutorial
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: beginner
  time_estimate: 10m
  status: draft
  aliases:
    - rust tutorial
    - embed ndelta
    - rust library
    - ndelta rust example
  prev: ../quickstart.md
  next: ./histories.md
---

# Embed ndelta in a Rust program

Build `handbook-sync` with the `handbook` files from [Quickstart](../quickstart.md). Requires Rust 1.92+.

## 1. Create the project

```bash
cargo new handbook-sync && cd handbook-sync
cargo add --git https://github.com/ImGajeed76/ndelta ndelta
```

Copy `handbook-v1.md` and `handbook-v2.md` into the project root (or create two text files larger than 200 bytes).

## 2. Encode and decode with defaults

Replace `src/main.rs` with:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let delta = ndelta::encode(&base, &new);
    let rebuilt = ndelta::decode(&base, &delta)?;
    assert_eq!(rebuilt, new);

    println!("delta: {} bytes (rebuilt {} bytes, identical)", delta.len(), rebuilt.len());
    Ok(())
}
```

Run it:

```bash
cargo run --quiet
```

!!! output
    ```text
    delta: 16 bytes (rebuilt 414 bytes, identical)
    ```

## 3. Add options, inspect metadata, and cap output and memory

Replace `src/main.rs` to attach a 5-byte check, inspect metadata with `inspect` (or `decoded_len`), and cap both output size and extra decode memory:

```rust
use ndelta::{DecodeOptions, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let enc_opts = Options::level(3).check(true);
    let checked = ndelta::encode_with(&base, &new, enc_opts);

    let info = ndelta::inspect(base.len(), &checked)?;
    let expected_len = info.output_len.expect("single-base delta has known length");
    let dec_opts = DecodeOptions::new()
        .max_output(1 << 20)
        .max_memory(Some(64 << 20));
    let rebuilt = ndelta::decode_with(&base, &checked, dec_opts)?;
    assert_eq!(rebuilt.len(), expected_len);

    println!("checked delta: {} bytes, rebuilds {} bytes", checked.len(), expected_len);
    Ok(())
}
```

Run `cargo run --quiet`:

!!! output
    ```text
    checked delta: 21 bytes, rebuilds 414 bytes
    ```

## 4. Handle decode errors

Update the import to `use ndelta::{DecodeOptions, Error, Options};` and insert these checks before `Ok(())`:

```rust
    let mut wrong_base = base.clone();
    wrong_base[0] ^= b' ';
    match ndelta::decode_with(&wrong_base, &checked, dec_opts) {
        Err(Error::Mismatch) => println!("wrong base: Mismatch"),
        other => panic!("unexpected: {other:?}"),
    }

    let tiny_cap = DecodeOptions::new().max_output(200);
    match ndelta::decode_with(&base, &checked, tiny_cap) {
        Err(Error::TooLarge) => println!("tiny cap: TooLarge"),
        other => panic!("unexpected: {other:?}"),
    }
```

Run `cargo run --quiet`:

!!! output
    ```text
    checked delta: 21 bytes, rebuilds 414 bytes
    wrong base: Mismatch
    tiny cap: TooLarge
    ```

`ndelta::Error` is `#[non_exhaustive]`; include a wildcard arm.

## 5. Reuse a `Decoder` across calls

Update the import to `use ndelta::{DecodeOptions, Decoder, Error, Options};` and insert this loop before `Ok(())`:

```rust
    let delta = ndelta::encode(&base, &new);
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    let pairs = [(&base[..], &delta[..]), (&base[..], &checked[..])];

    for (b, d) in pairs {
        decoder.decode_into(b, d, dec_opts, &mut out)?;
        assert_eq!(out, new);
    }
    println!("decoded {} deltas with one Decoder", pairs.len());
```

Run `cargo run --quiet`:

!!! output
    ```text
    checked delta: 21 bytes, rebuilds 414 bytes
    wrong base: Mismatch
    tiny cap: TooLarge
    decoded 2 deltas with one Decoder
    ```

Next: [Delta-compress a version history](./histories.md) or the [Rust API reference](../reference/rust-api.md).
