---
title: Quickstart
description: Encode a delta with ndelta, inspect its metadata, and rebuild the exact new file.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/quickstart
  type: tutorial
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: beginner
  time_estimate: 5m
  status: draft
  aliases:
    - quickstart
    - getting started
    - first delta
    - encode and decode
  prev: ./install.md
  next: ./tutorial/rust-library.md
---

# Quickstart

You need the `ndelta` CLI ([install it first](./install.md)).

## 1. Create two versions of a file

These two handbook revisions differ in three lines:

!!! diff "handbook-v1.md → handbook-v2.md"
    ```markdown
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
    ```

    ```markdown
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
    ```

???+ note "Create both files"
    ```bash
    mkdir handbook-demo && cd handbook-demo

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

Check their sizes:

```bash
wc -c handbook-v1.md handbook-v2.md
```

!!! output
    ```text
    404 handbook-v1.md
    414 handbook-v2.md
    818 total
    ```

## 2. Encode a delta

Write a delta from base `handbook-v1.md` to `handbook-v2.md`:

```bash
ndelta encode handbook-v1.md handbook-v2.md -o v2.nd
```

!!! output
    ```text
    wrote v2.nd: 414 -> 16 bytes (3.9% of new) in 0.7 ms
    ```

## 3. Inspect the delta

Inspect the rebuilt size, [integrity check](./how-to/untrusted-deltas.md), and [optional features](./reference/cargo-features.md):

```bash
ndelta info handbook-v1.md v2.nd
```

!!! output
    ```text
    delta     16 bytes
    rebuilds  414 bytes
    check     none
    coded as  copies and literals, coded for fast decoding
    needs     the base alone; no optional parts
    ```

## 4. Rebuild and verify the new file

Apply `v2.nd` to `handbook-v1.md`:

```bash
ndelta decode handbook-v1.md v2.nd -o rebuilt.md
```

!!! output
    ```text
    wrote rebuilt.md: 414 bytes from a 16-byte delta in 0.1 ms
    ```

Confirm `rebuilt.md` matches `handbook-v2.md` byte for byte:

```bash
cmp handbook-v2.md rebuilt.md && echo "identical"
```

!!! output
    ```text
    identical
    ```
