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

Pass earlier versions (files or deltas) to `ndelta`; the encoder considers the versions given, and deltas may name any earlier version for reverts, restores, and merges. In the walkthrough below, restoring deleted sections from an older revision shrinks the patch from **248 B** (against `v3.md` alone) to **12 B**.

## 1. Create a four-version history

Create a temporary directory and write four versions of an operations handbook (`v1.md`–`v4.md`). `v2.md` edits two lines, `v3.md` replaces the runbooks with a postmortem template, and `v4.md` restores the runbooks below the template:

???+ note "Create v1.md–v4.md"
    ```bash
    mkdir history-demo && cd history-demo

    cat <<'EOF' > v1.md
    # Operations Handbook

    Release: v1.4.0

    ## Runbooks

    ### High API latency
    1. Check `p99` latency by region in Grafana.
    2. Inspect database pool saturation and slow-query logs.
    3. Drain the slowest availability zone if errors exceed 1%.

    ### Queue backlog
    1. Verify worker pods are healthy and not crash-looping.
    2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
    3. Pause low-priority backfill tasks until lag drops below 60s.

    ### Rollback
    1. Re-tag the previous known-good image in the deploy manifest.
    2. Apply the rollback and watch error rates for 15 minutes.
    EOF

    cat <<'EOF' > v2.md
    # Operations Handbook

    Release: v1.5.0

    ## Runbooks

    ### High API latency
    1. Check `p99` latency by region in Grafana.
    2. Inspect database pool saturation and slow-query logs.
    3. Drain the slowest availability zone if errors exceed 1%.

    ### Queue backlog
    1. Verify worker pods are healthy and not crash-looping.
    2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
    3. Pause low-priority backfill tasks until lag drops below 60s.

    ### Rollback
    1. Re-tag the previous known-good image in the deploy manifest.
    2. Apply the rollback and watch error rates for 10 minutes.
    EOF

    cat <<'EOF' > v3.md
    # Operations Handbook

    Release: v1.6.0

    ## Postmortem template

    ### Summary
    - Incident ID, date, duration, and customer-visible impact.
    - Service owner and incident commander.

    ### Timeline (UTC)
    - Detection time, first mitigation, and full recovery.

    ### Root cause and follow-ups
    - Primary trigger and contributing factors.
    - Action items with owner and target week.
    EOF

    cat <<'EOF' > v4.md
    # Operations Handbook

    Release: v1.7.0

    ## Postmortem template

    ### Summary
    - Incident ID, date, duration, and customer-visible impact.
    - Service owner and incident commander.

    ### Timeline (UTC)
    - Detection time, first mitigation, and full recovery.

    ### Root cause and follow-ups
    - Primary trigger and contributing factors.
    - Action items with owner and target week.

    ## Runbooks

    ### High API latency
    1. Check `p99` latency by region in Grafana.
    2. Inspect database pool saturation and slow-query logs.
    3. Drain the slowest availability zone if errors exceed 1%.

    ### Queue backlog
    1. Verify worker pods are healthy and not crash-looping.
    2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
    3. Pause low-priority backfill tasks until lag drops below 60s.

    ### Rollback
    1. Re-tag the previous known-good image in the deploy manifest.
    2. Apply the rollback and watch error rates for 10 minutes.
    EOF
    ```

??? note "Inspect the diffs between versions"
    === "v1 → v2"
        !!! diff "v1.md → v2.md"
            ```markdown
            # Operations Handbook

            Release: v1.4.0

            ## Runbooks

            ### High API latency
            1. Check `p99` latency by region in Grafana.
            2. Inspect database pool saturation and slow-query logs.
            3. Drain the slowest availability zone if errors exceed 1%.

            ### Queue backlog
            1. Verify worker pods are healthy and not crash-looping.
            2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
            3. Pause low-priority backfill tasks until lag drops below 60s.

            ### Rollback
            1. Re-tag the previous known-good image in the deploy manifest.
            2. Apply the rollback and watch error rates for 15 minutes.
            ```

            ```markdown
            # Operations Handbook

            Release: v1.5.0

            ## Runbooks

            ### High API latency
            1. Check `p99` latency by region in Grafana.
            2. Inspect database pool saturation and slow-query logs.
            3. Drain the slowest availability zone if errors exceed 1%.

            ### Queue backlog
            1. Verify worker pods are healthy and not crash-looping.
            2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
            3. Pause low-priority backfill tasks until lag drops below 60s.

            ### Rollback
            1. Re-tag the previous known-good image in the deploy manifest.
            2. Apply the rollback and watch error rates for 10 minutes.
            ```

    === "v2 → v3"
        !!! diff "v2.md → v3.md"
            ```markdown
            # Operations Handbook

            Release: v1.5.0

            ## Runbooks

            ### High API latency
            1. Check `p99` latency by region in Grafana.
            2. Inspect database pool saturation and slow-query logs.
            3. Drain the slowest availability zone if errors exceed 1%.

            ### Queue backlog
            1. Verify worker pods are healthy and not crash-looping.
            2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
            3. Pause low-priority backfill tasks until lag drops below 60s.

            ### Rollback
            1. Re-tag the previous known-good image in the deploy manifest.
            2. Apply the rollback and watch error rates for 10 minutes.
            ```

            ```markdown
            # Operations Handbook

            Release: v1.6.0

            ## Postmortem template

            ### Summary
            - Incident ID, date, duration, and customer-visible impact.
            - Service owner and incident commander.

            ### Timeline (UTC)
            - Detection time, first mitigation, and full recovery.

            ### Root cause and follow-ups
            - Primary trigger and contributing factors.
            - Action items with owner and target week.
            ```

    === "v3 → v4"
        !!! diff "v3.md → v4.md"
            ```markdown
            # Operations Handbook

            Release: v1.6.0

            ## Postmortem template

            ### Summary
            - Incident ID, date, duration, and customer-visible impact.
            - Service owner and incident commander.

            ### Timeline (UTC)
            - Detection time, first mitigation, and full recovery.

            ### Root cause and follow-ups
            - Primary trigger and contributing factors.
            - Action items with owner and target week.
            ```

            ```markdown
            # Operations Handbook

            Release: v1.7.0

            ## Postmortem template

            ### Summary
            - Incident ID, date, duration, and customer-visible impact.
            - Service owner and incident commander.

            ### Timeline (UTC)
            - Detection time, first mitigation, and full recovery.

            ### Root cause and follow-ups
            - Primary trigger and contributing factors.
            - Action items with owner and target week.

            ## Runbooks

            ### High API latency
            1. Check `p99` latency by region in Grafana.
            2. Inspect database pool saturation and slow-query logs.
            3. Drain the slowest availability zone if errors exceed 1%.

            ### Queue backlog
            1. Verify worker pods are healthy and not crash-looping.
            2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
            3. Pause low-priority backfill tasks until lag drops below 60s.

            ### Rollback
            1. Re-tag the previous known-good image in the deploy manifest.
            2. Apply the rollback and watch error rates for 10 minutes.
            ```

## 2. Encode each version against its history (CLI)

Pass earlier versions oldest first, prefixing stored deltas with `-d`:

```bash
ndelta encode v1.md v2.md -o v2.nd
ndelta encode v1.md -d v2.nd v3.md -o v3.nd
ndelta encode v1.md -d v2.nd -d v3.nd v4.md -o v4-history.nd
```

!!! output
    ```text
    wrote v2.nd: 8 B (1.4% of 577 B) in 0.4 ms
    wrote v3.nd: 135 B (36.6% of 369 B) in 1.0 ms
    wrote v4-history.nd: 12 B (1.3% of 907 B) in 1.6 ms
    ```

Compare against encoding from `v3.md` alone:

```bash
ndelta encode v3.md v4.md -o v4-single.nd
```

!!! output
    ```text
    wrote v4-single.nd: 248 B (27.3% of 907 B) in 1.0 ms
    ```

`ndelta` reuses `v3.md` for the template and `v2.md` for the runbooks. Because `ndelta info` reads headers only by default, you can pass `/dev/null` as a placeholder base solely to inspect `requires` before fetching earlier versions from storage (for an exact rebuilt size and integrity check, pass `--decode` with the real history):

```bash
ndelta info /dev/null v4-history.nd
```

!!! output
    ```text
    delta     12 B
    rebuilds  unknown (pass --decode with earlier versions)
    check     none
    format    history, fast copies and literals
    requires  2 earlier versions
    ```

An exact revert to `v1.md` encodes in 1 byte:

```bash
ndelta encode v1.md -d v2.nd -d v3.nd -d v4-history.nd v1.md -o v5-revert.nd
```

!!! output
    ```text
    wrote v5-revert.nd: 1 B (0.17% of 577 B) in 0.2 ms
    ```

## 3. Decode a history delta (CLI)

Decode oldest first back to a full snapshot (`v1.md` so `v2.nd` can rebuild), or pass `v2.md v3.md` directly since `v4-history.nd` only needs 2 versions:

```bash
ndelta decode v1.md -d v2.nd -d v3.nd v4-history.nd -o v4-rebuilt.md
cmp v4.md v4-rebuilt.md && echo "identical"
```

!!! output
    ```text
    wrote v4-rebuilt.md: 907 B from 12 B delta in 0.2 ms
    identical
    ```

Passing too few versions reports the required count:

```bash
ndelta decode v3.md v4-history.nd -o v4-fail.md
```

!!! output
    ```text
    error: 'v4-history.nd' requires 2 earlier versions (oldest first): ndelta
           decode V1 'v3.md' 'v4-history.nd' -o 'v4-fail.md' (use -d DELTA for
           delta versions)
    ```

## 4. Stream a history in Rust with `Chain`

For sequential encoding or decoding without rebuilding earlier deltas on every call, use `ndelta::Chain` to keep earlier versions in memory according to `Options` (up to 1 GiB beyond the latest by default):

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

    // Decoding ignores encode levels; Options only sizes retention.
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
    v1 delta: 269 bytes
    v2 delta: 8 bytes
    v3 delta: 135 bytes
    v4 delta: 12 bytes
    rebuilt 4 versions identically
    resumed Chain::after wrote identical 12-byte v4 delta
    ```

In a long-lived history, save periodic full snapshots (`Version::Data`) and pass only the slice from the nearest snapshot; `Chain::after` rebuilds the retained versions once.

See the [Rust API reference](../reference/rust-api.md) for `Options::history_window`, `history_bytes`, `history_refs`, `Version`, and `Error::NeedsEarlier`.
