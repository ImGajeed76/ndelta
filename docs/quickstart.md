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
  status: published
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

??? note "Create both files"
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
    ![Terminal output of wc -c handbook-v1.md handbook-v2.md showing 404, 414, and 818 total bytes](./assets/terminal/quickstart-wc-light.png){ .light-only }
    ![Terminal output of wc -c handbook-v1.md handbook-v2.md showing 404, 414, and 818 total bytes](./assets/terminal/quickstart-wc-dark.png){ .dark-only }

## 2. Encode a delta

Write a delta from base `handbook-v1.md` to `handbook-v2.md`:

```bash
ndelta encode handbook-v1.md handbook-v2.md -o v2.nd
```

!!! output
    ![Terminal output: wrote v2.nd: 16 B (3.9% of 414 B)](./assets/terminal/quickstart-encode-light.png){ .light-only }
    ![Terminal output: wrote v2.nd: 16 B (3.9% of 414 B)](./assets/terminal/quickstart-encode-dark.png){ .dark-only }

## 3. Inspect the delta

Inspect the rebuilt size, [integrity check](./how-to/untrusted-deltas.md), and [optional features](./reference/cargo-features.md):

```bash
ndelta info handbook-v1.md v2.nd
```

!!! output
    ![Terminal output of ndelta info handbook-v1.md v2.nd showing delta 16 B, rebuilds 414 B, check none, format fast copies and literals, requires base file only](./assets/terminal/quickstart-info-light.png){ .light-only }
    ![Terminal output of ndelta info handbook-v1.md v2.nd showing delta 16 B, rebuilds 414 B, check none, format fast copies and literals, requires base file only](./assets/terminal/quickstart-info-dark.png){ .dark-only }

## 4. Rebuild and verify the new file

Apply `v2.nd` to `handbook-v1.md` and confirm `rebuilt.md` matches `handbook-v2.md` byte for byte:

```bash
ndelta decode handbook-v1.md v2.nd -o rebuilt.md
cmp handbook-v2.md rebuilt.md && echo "identical"
```

!!! output
    ![Terminal output: wrote rebuilt.md: 414 B from 16 B delta, followed by identical from cmp](./assets/terminal/quickstart-decode-light.png){ .light-only }
    ![Terminal output: wrote rebuilt.md: 414 B from 16 B delta, followed by identical from cmp](./assets/terminal/quickstart-decode-dark.png){ .dark-only }

From here, try [Embed ndelta in Rust](./tutorial/rust-library.md), [C and C++ bindings](./bindings/c/index.md), [Delta-compress a version history](./tutorial/histories.md), or [Choose a compression level](./how-to/choose-a-level.md).
