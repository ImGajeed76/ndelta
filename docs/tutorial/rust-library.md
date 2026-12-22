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

Copy `handbook-v1.md` and `handbook-v2.md` into the project root (or create them right here):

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

## 2. Encode and decode with defaults

Write `src/main.rs`:

```rust title="src/main.rs"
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
    ![Terminal output of cargo run --quiet: delta: 16 bytes (rebuilt 414 bytes, identical)](../assets/terminal/rust-step2-light.png){ .light-only }
    ![Terminal output of cargo run --quiet: delta: 16 bytes (rebuilt 414 bytes, identical)](../assets/terminal/rust-step2-dark.png){ .dark-only }

## 3. Add options, inspect metadata, and cap output and memory

Update `src/main.rs` to attach a 4-byte integrity check (5 bytes with tag), inspect metadata with `inspect`, and cap both output size and extra decode memory:

!!! diff "src/main.rs"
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
    ![Terminal output of cargo run --quiet: checked delta: 21 bytes, rebuilds 414 bytes](../assets/terminal/rust-step3-light.png){ .light-only }
    ![Terminal output of cargo run --quiet: checked delta: 21 bytes, rebuilds 414 bytes](../assets/terminal/rust-step3-dark.png){ .dark-only }

## 4. Handle decode errors

Import `Error` and check `Error::Mismatch` (wrong base) and `Error::TooLarge` (output cap exceeded):

!!! diff "src/main.rs"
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

    ```rust
    use ndelta::{DecodeOptions, Error, Options};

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
        Ok(())
    }
    ```

Run `cargo run --quiet`:

!!! output
    ![Terminal output of cargo run --quiet showing checked delta: 21 bytes, wrong base: Mismatch, and tiny cap: TooLarge](../assets/terminal/rust-step4-light.png){ .light-only }
    ![Terminal output of cargo run --quiet showing checked delta: 21 bytes, wrong base: Mismatch, and tiny cap: TooLarge](../assets/terminal/rust-step4-dark.png){ .dark-only }

`ndelta::Error` is `#[non_exhaustive]`; include a wildcard arm.

## 5. Reuse a `Decoder` across calls

Import `Decoder` and reuse one instance plus output buffer across multiple deltas:

!!! diff "src/main.rs"
    ```rust
    use ndelta::{DecodeOptions, Error, Options};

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
        Ok(())
    }
    ```

    ```rust
    use ndelta::{DecodeOptions, Decoder, Error, Options};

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

        let delta = ndelta::encode(&base, &new);
        let mut decoder = Decoder::new();
        let mut out = Vec::new();
        let pairs = [(&base[..], &delta[..]), (&base[..], &checked[..])];

        for (b, d) in pairs {
            decoder.decode_into(b, d, dec_opts, &mut out)?;
            assert_eq!(out, new);
        }
        println!("decoded {} deltas with one Decoder", pairs.len());
        Ok(())
    }
    ```

Run `cargo run --quiet`:

!!! output
    ![Terminal output of cargo run --quiet showing checked delta, Mismatch, TooLarge, and decoded 2 deltas with one Decoder](../assets/terminal/rust-step5-light.png){ .light-only }
    ![Terminal output of cargo run --quiet showing checked delta, Mismatch, TooLarge, and decoded 2 deltas with one Decoder](../assets/terminal/rust-step5-dark.png){ .dark-only }
