---
title: Delta-compress a version history
description: Encode and decode multi-version file histories with ndelta so reverts and merges reuse earlier versions automatically, on the CLI and with Rust Chain.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/tutorial/histories
  type: tutorial
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 10m
  status: draft
  aliases:
    - version histories
    - history delta
    - ndelta chain
    - multi-version delta
  prev: ./rust-library.md
  next: ../how-to/choose-a-level.md
---

# Delta-compress a version history

Pass earlier versions (files or deltas) to `ndelta` so reverts, restores, and merges copy from up to 17 prior versions (the previous version plus 16 earlier).

## 1. Create a four-version history

Create four versions of a handbook (`v1.md`..`v4.md`) where `v3.md` drops the runbooks and adds a postmortem template, and `v4.md` restores the runbooks while keeping the template:

```bash
printf '# Operations Handbook\n\nRelease: v1.4.0\n\n## Runbooks\n\n' > v1.md
seq -f '- Step %02g: check service health, verify queue depth, and confirm alerting thresholds.' 1 35 >> v1.md
sed 's/v1.4.0/v1.5.0/' v1.md > v2.md
printf '# Operations Handbook\n\nRelease: v1.6.0\n\n## Postmortem template\n\n' > v3.md
seq -f '- Item %02g: capture timeline, customer impact, root cause, and remediation owner.' 1 25 >> v3.md
sed 's/v1.6.0/v1.7.0/' v3.md > v4.md
printf '\n' >> v4.md
tail -n +5 v1.md >> v4.md
```

## 2. Encode each version against its history (CLI)

Pass earlier versions oldest first, prefixing stored deltas with `-d` (for a two-parent merge, list the other parent before the main parent):

```bash
ndelta encode v1.md v2.md -o v2.nd
ndelta encode v1.md -d v2.nd v3.md -o v3.nd
ndelta encode v1.md -d v2.nd -d v3.nd v4.md -o v4-history.nd
```

!!! output
    ```text
    wrote v2.nd: 3,063 -> 4 bytes (0.13% of new) in 0.2 ms
    wrote v3.nd: 2,089 -> 92 bytes (4.4% of new) in 1.2 ms
    wrote v4-history.nd: 5,113 -> 13 bytes (0.25% of new) in 1.2 ms
    ```

Compare against encoding from `v3.md` alone:

```bash
ndelta encode v3.md v4.md -o v4-single.nd
```

!!! output
    ```text
    wrote v4-single.nd: 5,113 -> 106 bytes (2.1% of new) in 1.1 ms
    ```

`ndelta` reuses `v3.md` for the template and `v2.md` for the runbooks. Inspect `v4-history.nd` with the history (to compute rebuilt size) or pass `/dev/null` to inspect `needs` before fetching earlier versions from storage:

```bash
ndelta info /dev/null v4-history.nd
```

!!! output
    ```text
    delta     13 bytes
    rebuilds  unknown without the earlier versions
    check     none
    coded as  history (versions 1, 2 back) > copies and literals, coded for fast
              decoding
    needs     the 2 versions before it; no optional parts
    ```

An exact revert within the look-back window encodes in 1 byte (the format's 1-byte reference tag reaches up to 33 versions back):

```bash
ndelta encode v1.md -d v2.nd -d v3.nd -d v4-history.nd v1.md -o v5-revert.nd
```

!!! output
    ```text
    wrote v5-revert.nd: 3,063 -> 1 bytes (0.033% of new) in 0.3 ms
    ```

## 3. Decode a history delta (CLI)

Pass earlier versions oldest first back to a full snapshot (here `v1.md` so `v2.nd` can rebuild), or pass raw `v2.md v3.md` directly since `v4-history.nd` only needs 2 versions back:

```bash
ndelta decode v1.md -d v2.nd -d v3.nd v4-history.nd -o v4-rebuilt.md
```

!!! output
    ```text
    wrote v4-rebuilt.md: 5,113 bytes from a 13-byte delta in 0.2 ms
    ```

Passing too few versions reports the required count:

```bash
ndelta decode v3.md v4-history.nd -o v4-rebuilt.md
```

!!! output
    ```text
    error: 'v4-history.nd' needs the 2 versions before it, oldest first: ndelta
           decode V1 'v3.md' 'v4-history.nd' -o NEW (a version may be -d DELTA)
    ```

## 4. Stream a history in Rust with `Chain`

For sequential encoding or decoding without rebuilding earlier deltas on every call, use `ndelta::Chain` to keep the rolling 17-version window in memory:

```rust
use ndelta::{Chain, DecodeOptions, Options, Version};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let v1 = std::fs::read("v1.md")?;
    let v2 = std::fs::read("v2.md")?;
    let v3 = std::fs::read("v3.md")?;
    let v4 = std::fs::read("v4.md")?;

    let mut writer = Chain::new(Options::level(3));
    let mut deltas = Vec::new();
    for (i, ver) in [&v1, &v2, &v3, &v4].iter().enumerate() {
        let d = writer.push(ver);
        println!("v{} delta: {} bytes", i + 1, d.len());
        deltas.push(d);
    }

    // Decoding ignores encode levels; Options only sizes the window.
    let mut reader = Chain::new(Options::default());
    let mut rebuilt = Vec::new();
    for d in &deltas {
        rebuilt.push(reader.read(d, DecodeOptions::new())?);
    }
    assert_eq!(rebuilt, vec![v1.clone(), v2.clone(), v3.clone(), v4.clone()]);
    println!("rebuilt {} versions identically", rebuilt.len());

    // Resume from stored versions (Version::Delta(&deltas[0]) works too):
    let history = [Version::Data(&v1), Version::Delta(&deltas[1]), Version::Delta(&deltas[2])];
    let mut resumed = Chain::after(&history, Options::level(3), DecodeOptions::new())?;
    let v4_again = resumed.push(&v4);
    assert_eq!(v4_again, deltas[3]);
    // One-shot random-access decode against a stored slice:
    assert_eq!(ndelta::decode(&history, &deltas[3])?, v4);
    println!("resumed Chain::after wrote identical {}-byte v4 delta", v4_again.len());
    Ok(())
}
```

!!! output
    ```text
    v1 delta: 118 bytes
    v2 delta: 4 bytes
    v3 delta: 92 bytes
    v4 delta: 13 bytes
    rebuilt 4 versions identically
    resumed Chain::after wrote identical 13-byte v4 delta
    ```

In a long-lived version store, store periodic full snapshots (`Version::Data`) or pass only the trailing slice back to the nearest snapshot; `Chain::after` rebuilds only the trailing window once.

See the [Rust API reference](../reference/rust-api.md) for `history_window`, `Version`, and `Error::NeedsEarlier`.
